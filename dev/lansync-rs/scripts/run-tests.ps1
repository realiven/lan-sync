# LanSync 最小回归：单元测试 + 端到端自检
# 由项目根 run-tests.bat 双击调用；也可手动：
#   powershell -NoProfile -ExecutionPolicy Bypass -File dev\lansync-rs\scripts\run-tests.ps1
# 结果写到 <项目根>\.runtime\runs\<时间戳>-local-test\（RESULT.txt + 各日志），AI 可直接读取。
$ErrorActionPreference = "Continue"

# dlltool/as 在 GNU 工具链的 self-contained 目录里，不在默认 PATH；
# 清理过 target 后首次编译依赖需要它（否则报 dlltool.exe: program not found）。
$toolchain = Join-Path $env:USERPROFILE '.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
if (Test-Path $toolchain) { $env:PATH = "$toolchain;$env:PATH" }

$scriptDir = $PSScriptRoot
$crateDir  = Split-Path $scriptDir -Parent
$projRoot  = Split-Path (Split-Path $crateDir -Parent) -Parent
$stamp     = Get-Date -Format "yyyyMMdd-HHmmss"
$runDir    = Join-Path $projRoot ".runtime\runs\$stamp-local-test"
$workdir   = Join-Path $projRoot ".runtime\tmp\selftest-$stamp"
New-Item -ItemType Directory -Force -Path $runDir  | Out-Null
New-Item -ItemType Directory -Force -Path $workdir | Out-Null
try { Start-Transcript -Path (Join-Path $runDir "console.log") -Force | Out-Null } catch {}

$testOk = $false; $buildOk = $false; $selfOk = $false; $selfCode = "未运行"
$fatal = ""

# 找 cargo：优先 PATH，其次默认安装位置
$cargo = $null
$cmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($cmd) { $cargo = $cmd.Source }
else {
    $cand = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $cand) { $cargo = $cand }
}
if (-not $cargo) {
    $fatal = "找不到 cargo。请先安装 Rust（https://rustup.rs），装完重新运行本脚本。"
} else {
    Write-Host "使用 cargo: $cargo"
    Push-Location $crateDir
    try {
        Write-Host "`n== 1/3 单元测试 cargo test ==" -ForegroundColor Cyan
        & $cargo test 2>&1 | Tee-Object -FilePath (Join-Path $runDir "cargo-test.log")
        $testOk = ($LASTEXITCODE -eq 0)

        Write-Host "`n== 2/3 构建调试版 cargo build ==" -ForegroundColor Cyan
        & $cargo build 2>&1 | Tee-Object -FilePath (Join-Path $runDir "cargo-build.log")
        $buildOk = ($LASTEXITCODE -eq 0)
    }
    finally { Pop-Location }

    $exe = Join-Path $crateDir "target\debug\lan-sync.exe"
    if ($buildOk -and (Test-Path $exe)) {
        Write-Host "`n== 3/3 端到端自检 selftest ==" -ForegroundColor Cyan
        & $exe selftest --workdir $workdir 2>&1 | Tee-Object -FilePath (Join-Path $runDir "selftest.log")
        $selfCode = $LASTEXITCODE
        $selfOk = ($LASTEXITCODE -eq 0)
    }
    else {
        $fatal = "构建失败或找不到 target\debug\lan-sync.exe，跳过 selftest。"
    }
}

$summary = @(
    "LanSync 本地测试 $stamp",
    "单元测试 cargo test : $(if($testOk){'通过'}else{'失败'})",
    "构建 cargo build     : $(if($buildOk){'通过'}else{'失败'})",
    "端到端 selftest      : $(if($selfOk){'通过'}else{'失败'}（退出码 $selfCode，0 = 全过）",
    $(if($fatal){""; "注意：$fatal"} else {""}),
    "日志目录：$runDir",
    "自检工作目录：$workdir"
) -join "`r`n"
$summary | Set-Content -Path (Join-Path $runDir "RESULT.txt") -Encoding UTF8

Write-Host "`n================ 结果 ================" -ForegroundColor Green
Write-Host $summary
Write-Host "`n不用复制粘贴，直接跟 AI 说“跑完了”即可。" -ForegroundColor Yellow
try { Stop-Transcript | Out-Null } catch {}
Read-Host "按回车关闭窗口"