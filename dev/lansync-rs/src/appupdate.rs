//! 自动更新的落地步骤：生成 PowerShell 替换脚本并排程。
//!
//! 脚本等待旧进程退出、备份旧 exe、写入新 exe、同步双名入口、重新启动，
//! 并把真实阶段写进 `update/apply-status.json`。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::Value;

pub const SERVICE_NAME: &str = "LanSync";

pub struct ApplyParams {
    pub target: PathBuf,
    pub new_exe: PathBuf,
    /// WebView2Loader.dll 新文件路径（可选：旧版原生界面 release 没有该资产）。
    pub new_loader: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub mode: String,
    pub restart_argv: Vec<String>,
    pub ui_port: i64,
    pub sibling: Option<PathBuf>,
    pub pid: u32,
    pub version: String,
    pub device_id: String,
    /// 等待旧进程退出的秒数（默认 90；测试可缩短）。
    pub wait_seconds: u32,
}

pub fn status_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update").join("apply-status.json")
}

pub fn read_status(data_dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(status_path(data_dir)).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub fn build_script(params: &ApplyParams) -> String {
    let update_dir = params.data_dir.join("update");
    let log_path = update_dir.join("apply.log");
    let status_file = status_path(&params.data_dir);
    let args = params
        .restart_argv
        .iter()
        .map(|arg| ps_quote(arg))
        .collect::<Vec<_>>()
        .join(",");
    let sibling = params
        .sibling
        .as_ref()
        .map(|path| ps_quote(&path.to_string_lossy()))
        .unwrap_or_else(|| "''".to_string());
    format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$log = {log}
$statusFile = {status}
# Windows PowerShell 5.1 的 -LiteralPath 不支持 >260 字符长路径；程序装在长目录
# 时直接替换会静默失败。这里统一在进程内启用长路径支持，并把路径转成 \\?\ 形式。
try {{ [AppContext]::SetSwitch('Switch.System.IO.UseLegacyPathHandling', $false); [AppContext]::SetSwitch('Switch.System.IO.BlockLongPaths', $false) }} catch {{ }}
function LongPath($p) {{
  if ([string]::IsNullOrEmpty($p)) {{ return $p }}
  if ($p.StartsWith('\\?\')) {{ return $p }}
  if ($p.StartsWith('\\')) {{ return '\\?\UNC\' + $p.Substring(2) }}
  return '\\?\' + $p
}}
function Log($m) {{ Add-Content -LiteralPath (LongPath $log) -Value ((Get-Date -Format 'HH:mm:ss') + '  ' + $m) -Encoding utf8 -ErrorAction SilentlyContinue }}
function Step($pct, $phase, $detail, $done, $ok) {{
  Log ($phase + ' - ' + $detail)
  $obj = @{{ percent=$pct; phase=$phase; detail=$detail; at=(Get-Date -Format 'o'); done=$done; ok=$ok }}
  try {{ $obj | ConvertTo-Json -Compress | Set-Content -LiteralPath (LongPath $statusFile) -Encoding utf8 -ErrorAction Stop }}
  catch {{ try {{ [System.IO.File]::WriteAllText((LongPath $statusFile), ($obj | ConvertTo-Json -Compress)) }} catch {{ }} }}
}}
function Remove-ScriptSelf {{
  try {{ if ($PSCommandPath -and (Test-Path -LiteralPath $PSCommandPath)) {{ Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction Stop }} }} catch {{ }}
}}
function Finish($ok, $phase, $detail) {{ Step 100 $phase $detail $true $ok; Remove-ScriptSelf }}
Log '=== begin update ==='
Step 96 '正在准备替换' '等待旧程序退出，释放 exe 文件' $false $false

$target = {target}
$workdir = Split-Path -Parent $target
$new = {new_exe}
$sibling = {sibling}
$mode = {mode}
$restartArgs = @({args})
$pidToWait = {pid}
$uiPort = {ui_port}
$dataDir = {data_dir}
$version = {version}
$deviceId = {device_id}
$waitSeconds = {wait_seconds}
$targetName = [System.IO.Path]::GetFileName($target)
$targetL = LongPath $target
$newL = LongPath $new
$siblingL = if ($sibling) {{ LongPath $sibling }} else {{ '' }}
$backup = $target + '.old'
$backupL = LongPath $backup
$newLoader = {new_loader}
$loaderDst = Join-Path $workdir 'WebView2Loader.dll'
$loaderDstL = LongPath $loaderDst
$loaderBak = $loaderDst + '.old'
$loaderBakL = LongPath $loaderBak
$script:loaderExisted = Test-Path -LiteralPath $loaderDstL
$script:loaderOrigHash = ''
if ($script:loaderExisted) {{ try {{ $script:loaderOrigHash = (Get-FileHash -LiteralPath $loaderDstL -Algorithm SHA256 -ErrorAction Stop).Hash }} catch {{ $script:loaderOrigHash = '' }} }}

function Restore-Loader {{
  if (-not $newLoader) {{ return $true }}
  if (-not (Test-Path -LiteralPath $loaderBakL)) {{
    # 无 .old 备份时先看目标是否仍是脚本启动时的原文件（如 Move-Item 备份失败根本没移走）：
    # 原文件哈希一致说明 loader 完好未动，必须判恢复成功而不是谎报恢复失败让用户手动覆盖。
    $origOk = $false
    if ($script:loaderExisted -and $script:loaderOrigHash -and (Test-Path -LiteralPath $loaderDstL)) {{
      try {{ $origOk = ((Get-FileHash -LiteralPath $loaderDstL -Algorithm SHA256 -ErrorAction Stop).Hash -eq $script:loaderOrigHash) }} catch {{ $origOk = $false }}
    }}
    if ($origOk) {{ return $true }}
    if ($script:loaderExisted) {{ return $false }}
    for ($i = 0; $i -lt 10; $i++) {{
      try {{
        if (Test-Path -LiteralPath $loaderDstL) {{ Remove-Item -LiteralPath $loaderDstL -Force -ErrorAction Stop }}
        return (-not (Test-Path -LiteralPath $loaderDstL))
      }} catch {{ Start-Sleep -Milliseconds 500 }}
    }}
    return (-not (Test-Path -LiteralPath $loaderDstL))
  }}
  try {{ $bakHash = (Get-FileHash -LiteralPath $loaderBakL -Algorithm SHA256 -ErrorAction Stop).Hash }} catch {{ return $false }}
  for ($i = 0; $i -lt 10; $i++) {{
    try {{
      Copy-Item -LiteralPath $loaderBakL -Destination $loaderDstL -Force -ErrorAction Stop
      $dstHash = (Get-FileHash -LiteralPath $loaderDstL -Algorithm SHA256 -ErrorAction Stop).Hash
      if ($dstHash -eq $bakHash) {{
        Remove-Item -LiteralPath $loaderBakL -Force -ErrorAction SilentlyContinue
        return $true
      }}
    }} catch {{
      Log ('restore loader retry ' + $i + ': ' + $_.Exception.Message)
    }}
    Start-Sleep -Milliseconds 500
  }}
  return $false
}}

function Restore-Exe {{
  if (-not (Test-Path -LiteralPath $backupL)) {{ return $false }}
  for ($i = 0; $i -lt 10; $i++) {{
    try {{
      Copy-Item -LiteralPath $backupL -Destination $targetL -Force -ErrorAction Stop
      $same = ((Get-FileHash -LiteralPath $targetL -Algorithm SHA256 -ErrorAction Stop).Hash -eq (Get-FileHash -LiteralPath $backupL -Algorithm SHA256 -ErrorAction Stop).Hash)
      if ($same) {{
        if ($sibling) {{ Copy-Item -LiteralPath $targetL -Destination $siblingL -Force -ErrorAction Stop }}
        Remove-Item -LiteralPath $backupL -Force -ErrorAction SilentlyContinue
        return $true
      }}
    }} catch {{ Log ('restore exe retry ' + $i + ': ' + $_.Exception.Message) }}
    Start-Sleep -Milliseconds 500
  }}
  return $false
}}

function Write-Sums {{
  try {{
    $sumsL = LongPath (Join-Path $workdir 'SHA256SUMS.txt')
    $lines = @()
    if (Test-Path -LiteralPath $targetL) {{
      $h1 = (Get-FileHash -LiteralPath $targetL -Algorithm SHA256 -ErrorAction Stop).Hash.ToLower()
      $lines += ($h1 + '  ' + $targetName)
    }}
    if (Test-Path -LiteralPath $loaderDstL) {{
      $h2 = (Get-FileHash -LiteralPath $loaderDstL -Algorithm SHA256 -ErrorAction Stop).Hash.ToLower()
      $lines += ($h2 + '  ' + [System.IO.Path]::GetFileName($loaderDst))
    }}
    if ($lines.Count -gt 0) {{
      [System.IO.File]::WriteAllText($sumsL, (($lines -join "`n") + "`n"), [System.Text.Encoding]::ASCII)
      Log 'SHA256SUMS.txt updated'
    }}
  }} catch {{ Log ('write SHA256SUMS failed: ' + $_.Exception.Message) }}
}}

function Clean-Loader {{
  if ($newLoader) {{
    Remove-Item -LiteralPath $loaderBakL -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath (LongPath $newLoader) -Force -ErrorAction SilentlyContinue
  }}
}}

function Test-OldRunning {{
  $proc = Get-Process -Id $pidToWait -ErrorAction SilentlyContinue
  if ($null -eq $proc) {{ return $false }}
  # 防止 PID 被系统复用后误等一个无关进程。
  if ($proc.ProcessName -ne [System.IO.Path]::GetFileNameWithoutExtension($target)) {{ return $false }}
  return $true
}}

function Get-Hello($port) {{
  try {{
    $req = [System.Net.HttpWebRequest]::Create(('http://127.0.0.1:' + $port + '/api/hello'))
    $req.Proxy = $null
    $req.Timeout = 1200
    $req.ReadWriteTimeout = 1200
    $resp = $req.GetResponse()
    $reader = New-Object System.IO.StreamReader($resp.GetResponseStream())
    $text = $reader.ReadToEnd()
    $reader.Close()
    $resp.Close()
    return ($text | ConvertFrom-Json)
  }} catch {{ return $null }}
}}

# 校验端口上跑的是「本次更新后的新版本、同一设备」的 LanSync。
# 只探测 TCP 端口不够：旧进程可能还活着并占着界面端口，会被误当成新版本已启动。
# device_id 是本数据目录随机生成并持久化的，配合 version 足以确认是新版本同一实例。
function Get-ServicePid {{
  try {{
    $out = sc.exe queryex {service} 2>&1 | Out-String
    if ($out -match 'PID\s*:\s*(\d+)') {{ return [int]$Matches[1] }}
  }} catch {{ }}
  return 0
}}

function Test-NewApp {{
  # 同机不同数据目录的 device_id 相同；必须额外核对响应进程 pid 确实是本次拉起的进程，
  # 否则同机另一个同版本实例占着更前面的端口时会被误判为“新版本已启动”。
  for ($p = $uiPort; $p -lt ($uiPort + 12); $p++) {{
    $h = Get-Hello $p
    if ($null -eq $h) {{ continue }}
    if ($h.app -ne 'LanSync') {{ continue }}
    if ($h.version -ne $version) {{ continue }}
    if ($h.device_id -ne $deviceId) {{ continue }}
    $hpid = 0
    try {{ $hpid = [int]$h.pid }} catch {{ $hpid = 0 }}
    if ($hpid -le 0) {{ continue }}
    if ($mode -eq 'service') {{
      $spid = Get-ServicePid
      if ($spid -le 0 -or $hpid -ne $spid) {{ continue }}
    }} elseif (-not ($script:startedIds -contains $hpid)) {{
      continue
    }}
    return $true
  }}
  return $false
}}

$startedIds = @()
function Start-App {{
  if ($restartArgs.Count -gt 0) {{
    $proc = Start-Process -FilePath $target -WorkingDirectory $workdir -ArgumentList $restartArgs -PassThru
  }} else {{
    $proc = Start-Process -FilePath $target -WorkingDirectory $workdir -PassThru
  }}
  if ($null -ne $proc) {{ $script:startedIds += $proc.Id }}
  else {{ Log 'Start-Process 返回空（启动失败，可能被杀软/组策略拦截）' }}
}}
function Stop-Started {{
  foreach ($id in $startedIds) {{
    $proc = Get-Process -Id $id -ErrorAction SilentlyContinue
    if ($null -ne $proc -and $proc.ProcessName -eq [System.IO.Path]::GetFileNameWithoutExtension($target)) {{
      Stop-Process -Id $id -Force
    }}
  }}
  $script:startedIds = @()
}}
function Restart-Old {{
  if ($mode -eq 'service') {{
    $svcOut = sc.exe start {service} 2>&1 | Out-String
    Log ('sc restart -> ' + $svcOut.Trim())
  }}
  else {{ Start-App }}
}}

if ($mode -eq 'service') {{
  Log 'stopping service'
  $svcOut = sc.exe stop {service} 2>&1 | Out-String
  Log ('sc stop -> ' + $svcOut.Trim())
}}
$oldGone = $false
for ($i = 0; $i -lt ($waitSeconds * 2); $i++) {{
  if (-not (Test-OldRunning)) {{ $oldGone = $true; break }}
  Start-Sleep -Milliseconds 500
}}
if (-not $oldGone) {{
  Log ('old process still running after ' + $waitSeconds + 's, abort without touching files')
  Finish $false '更新取消' '旧程序没有退出（可能卡在弹窗或后台），已取消替换、程序文件未改动'
  # 仅服务模式前面执行过 sc stop 才需要重拉服务；非服务模式旧进程本来就没退出，
  # 绝不能 Start-App 再拉起一个抢锁空等的第二实例。
  if ($mode -eq 'service') {{ Restart-Old }}
  exit 1
}}
Log 'old process gone'
Step 97 '旧程序已退出' 'exe 文件句柄已释放，开始替换' $false $false

Remove-Item -LiteralPath $backupL -Force -ErrorAction SilentlyContinue
$moved = $false
for ($i = 0; $i -lt 20; $i++) {{
  try {{ Move-Item -LiteralPath $targetL -Destination $backupL -Force -ErrorAction Stop; $moved = $true; break }}
  catch {{ Start-Sleep -Milliseconds 500 }}
}}
if (-not $moved) {{
  Log 'rename target failed'
  Finish $false '更新失败' '无法备份当前程序文件（可能被安全软件锁定），已恢复旧版本'
  Restart-Old
  exit 1
}}

$copied = $false
for ($i = 0; $i -lt 20; $i++) {{
  try {{ Copy-Item -LiteralPath $newL -Destination $targetL -Force -ErrorAction Stop; $copied = $true; break }}
  catch {{ Start-Sleep -Milliseconds 500 }}
}}
if (-not $copied) {{
  Log 'copy new exe failed, rolling back'
  $restored = $false
  for ($i = 0; $i -lt 10; $i++) {{
    try {{ Move-Item -LiteralPath $backupL -Destination $targetL -Force -ErrorAction Stop; $restored = $true; break }}
    catch {{ Start-Sleep -Milliseconds 500 }}
  }}
  if ($restored) {{
    Finish $false '更新失败' '无法写入新程序文件（可能被安全软件锁定），已恢复旧版本'
  }} else {{
    Finish $false '更新失败' '无法写入新程序文件，且自动恢复旧版本失败；请到发布页手动下载便携包覆盖'
  }}
  Restart-Old
  exit 1
}}

if ($sibling) {{
  try {{ Copy-Item -LiteralPath $targetL -Destination $siblingL -Force -ErrorAction Stop; Log 'sibling synced' }}
  catch {{ Log 'sibling sync failed' }}
}}
if ($newLoader) {{
  $loaderBakOk = $true
  Remove-Item -LiteralPath $loaderBakL -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $loaderDstL) {{
    try {{
      Move-Item -LiteralPath $loaderDstL -Destination $loaderBakL -Force -ErrorAction Stop
      if (-not (Test-Path -LiteralPath $loaderBakL)) {{ $loaderBakOk = $false }}
    }} catch {{
      $loaderBakOk = $false
      Log ('loader backup failed: ' + $_.Exception.Message)
    }}
  }}
  if (-not $loaderBakOk) {{
    # 备份旧 loader 失败绝不继续覆盖目标，否则回滚拿不到旧 DLL 还会谎报「已恢复旧版本」。
    Log 'backup loader failed, restore exe and abort'
    $loaderOk = (Restore-Loader) -eq $true
    $exeOk = (Restore-Exe) -eq $true
    Remove-Item -LiteralPath $newL -Force -ErrorAction SilentlyContinue
    Write-Sums
    if ($loaderOk -and $exeOk) {{
      Finish $false '更新失败' '无法备份 WebView2Loader.dll（可能被占用），未覆盖新文件，已恢复旧版本'
    }} else {{
      Finish $false '更新失败' '无法备份 WebView2Loader.dll，且自动恢复旧版本未完全成功；请手动用便携包覆盖'
    }}
    Restart-Old
    exit 1
  }}
  $lcopied = $false
  for ($i = 0; $i -lt 20; $i++) {{
    try {{ Copy-Item -LiteralPath (LongPath $newLoader) -Destination $loaderDstL -Force -ErrorAction Stop; $lcopied = $true; break }}
    catch {{ Start-Sleep -Milliseconds 500 }}
  }}
  if (-not $lcopied) {{
    Log 'copy loader failed, rolling back exe'
    $loaderOk = (Restore-Loader) -eq $true
    $exeOk = (Restore-Exe) -eq $true
    Write-Sums
    if ($loaderOk -and $exeOk) {{
      Finish $false '更新失败' '无法写入 WebView2Loader.dll（可能被安全软件锁定），已恢复旧版本'
    }} else {{
      Finish $false '更新失败' '无法写入 WebView2Loader.dll，且自动恢复旧版本未完全成功；请手动用便携包覆盖'
    }}
    Restart-Old
    exit 1
  }}
  Log 'loader replaced'
}}
Log 'replace done'
Step 98 '程序文件已替换' '新版本已写入，准备重新启动' $false $false

if ($mode -eq 'service') {{
  Log 'starting service'
  Step 99 '正在启动后台服务' '正在重新启动 LanSync 服务' $false $false
  $svcOut = sc.exe start {service} 2>&1 | Out-String
  Log ('sc start -> ' + $svcOut.Trim())
  # 慢盘/迁移时服务首次 HTTP 就绪可能超过 3 秒：轮询最多 18 秒再判失败。
  $svcStarted = $false
  for ($i = 0; $i -lt 12; $i++) {{
    Step 99 '正在启动后台服务' ('第 ' + ($i + 1) + '/12 次确认新版本服务接口') $false $false
    Start-Sleep -Milliseconds 1500
    if (Test-NewApp) {{ $svcStarted = $true; break }}
  }}
  if ($svcStarted) {{
    Log ('new version ' + $version + ' confirmed listening')
    Remove-Item -LiteralPath $backupL -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $newL -Force -ErrorAction SilentlyContinue
    Clean-Loader
    Write-Sums
    Finish $true '更新完成' ('后台服务已启动，新版本 v' + $version + ' 运行中')
  }} else {{
    Log 'service start failed, rolling back'
    # 回滚覆盖前必须先确认服务在 SCM 中已 STOPPED（而不是只看 HTTP 接口是否应答），
    # 否则服务 HTTP 未起来但进程仍在时，Test-NewApp 立即为 false 导致在文件占用中回滚。
    $stopOut = sc.exe stop {service} 2>&1 | Out-String
    Log ('sc stop before rollback -> ' + $stopOut.Trim())
    for ($i = 0; $i -lt 40; $i++) {{
      $q = sc.exe query {service} 2>&1 | Out-String
      if ($q -match 'STATE\s*:\s*\d+\s+STOPPED') {{ break }}
      Start-Sleep -Milliseconds 500
    }}
    Start-Sleep -Milliseconds 500
    $loaderOk = (Restore-Loader) -eq $true
    $exeOk = (Restore-Exe) -eq $true
    Remove-Item -LiteralPath $newL -Force -ErrorAction SilentlyContinue
    Write-Sums
    $svcOut = sc.exe start {service} 2>&1 | Out-String
    Log ('sc restart after rollback -> ' + $svcOut.Trim())
    if ($loaderOk -and $exeOk) {{
      Finish $false '启动失败' '服务未能启动新版本，已恢复并启动旧版本'
    }} else {{
      Finish $false '启动失败' '服务未能启动新版本，且自动恢复旧版本未完全成功；请手动用便携包覆盖'
    }}
  }}
}} else {{
  Start-Sleep -Seconds 2
  for ($i = 0; $i -lt 6; $i++) {{
    Step 99 '正在启动新版本' ('第 ' + ($i + 1) + ' 次尝试启动 LanSync') $false $false
    Start-App
    Start-Sleep -Seconds 2
    if (Test-NewApp) {{
      Log ('new version ' + $version + ' confirmed listening')
      Remove-Item -LiteralPath $backupL -Force -ErrorAction SilentlyContinue
      Remove-Item -LiteralPath $newL -Force -ErrorAction SilentlyContinue
      Clean-Loader
      Write-Sums
      Finish $true '更新完成' ('新版本 v' + $version + ' 已启动')
      exit 0
    }}
  }}
  Log 'new version failed to start, rolling back'
  Stop-Started
  Start-Sleep -Seconds 1
  $loaderOk = (Restore-Loader) -eq $true
  $exeOk = (Restore-Exe) -eq $true
  Remove-Item -LiteralPath $newL -Force -ErrorAction SilentlyContinue
  Write-Sums
  if ($loaderOk -and $exeOk) {{
    Finish $false '启动失败' '新版本未能自动启动，已恢复旧版本'
  }} else {{
    Finish $false '启动失败' '新版本未能自动启动，且自动恢复旧版本未完全成功；请手动用便携包覆盖'
  }}
  Start-App
  exit 1
}}
Log '=== done ==='
"#,
        log = ps_quote(&log_path.to_string_lossy()),
        status = ps_quote(&status_file.to_string_lossy()),
        target = ps_quote(&params.target.to_string_lossy()),
        new_exe = ps_quote(&params.new_exe.to_string_lossy()),
        new_loader = params.new_loader.as_ref().map(|p| ps_quote(&p.to_string_lossy())).unwrap_or_else(|| "''".to_string()),
        sibling = sibling,
        mode = ps_quote(&params.mode),
        args = args,
        pid = params.pid,
        ui_port = params.ui_port,
        data_dir = ps_quote(&params.data_dir.to_string_lossy()),
        version = ps_quote(&params.version),
        device_id = ps_quote(&params.device_id),
        wait_seconds = params.wait_seconds.max(1),
        service = SERVICE_NAME,
    )
}

pub fn schedule(params: &ApplyParams) -> Result<PathBuf> {
    let update_dir = params.data_dir.join("update");
    std::fs::create_dir_all(&update_dir)?;
    // 每次用随机脚本名并独占创建，降低数据目录可写时被预置脚本替换的风险。
    let script = update_dir.join(format!(
        "apply_update-{}-{}.ps1",
        std::process::id(),
        crate::util::now_ns()
    ));
    let text = build_script(params);
    let mut bytes = vec![0xEF, 0xBB, 0xBF]; // UTF-8 BOM：PowerShell 5.1 必需
    bytes.extend_from_slice(text.as_bytes());
    write_new_file(&script, &bytes)?;
    let status = status_path(&params.data_dir);
    // 先备份旧 status：若 spawn 失败要恢复，避免旧结果丢失、用户看不到上次失败原因。
    let old_status = std::fs::read(&status).ok();
    if status.exists() {
        let _ = std::fs::remove_file(&status);
    }
    let powershell = crate::util::system_tool(
        "WindowsPowerShell/v1.0/powershell.exe",
        "powershell.exe",
    );
    let mut child = std::process::Command::new(powershell)
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script)
        .spawn()
        .map_err(|err| {
            if let Some(bytes) = &old_status {
                let _ = std::fs::write(&status, bytes);
            }
            anyhow!("启动更新脚本失败：{err}")
        })?;
    // 脚本正常情况下会等旧进程退出（最长 90 秒），绝不会立刻结束。
    // 瞬间退出说明它被组策略/安全软件拦截或语法拒绝：此时不能直接退出程序，
    // 否则用户只看到窗口消失、没有任何提示。
    std::thread::sleep(Duration::from_millis(500));
    if let Ok(Some(exit_status)) = child.try_wait() {
        let _ = std::fs::remove_file(&script);
        // 恢复旧状态，避免上次的失败原因被静默丢失。
        if let Some(bytes) = &old_status {
            let _ = std::fs::write(&status, bytes);
        }
        return Err(anyhow!(
            "更新脚本启动后立即退出（{}），可能被安全软件或组策略拦截，程序未改动",
            exit_status
        ));
    }
    cleanup_stale(&update_dir);
    Ok(script)
}

/// 独占创建（create_new）：同名脚本已存在时直接失败，绝不覆盖别人预置的文件。
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| anyhow!("创建更新脚本失败：{err}"))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// 清理 update 目录里超过 24 小时的旧脚本/下载包/回滚残留，避免失败重试不断堆积；
/// 只删我们自己的文件，且保留时间余量以免误删并发/刚重启的更新。
/// 供启动后 5 秒与每 6 小时周期清理调用：删除更新目录里遗留的旧脚本与下载临时包。
pub fn cleanup_stale_updates(data_dir: &Path) {
    cleanup_stale(&data_dir.join("update"));
}

fn cleanup_stale(update_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(update_dir) else {
        return;
    };
    // 启动时做一次“失败残留”归零：脚本结束（成功或回滚）后自身已无用途，
    // 但无法安全自删正在执行的脚本，于是保留 10 分钟余量供更新结果排查；
    // 回滚遗留的 lan-sync-*.exe / .exe.old 同理。
    let recent = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(600))
        .unwrap_or(std::time::UNIX_EPOCH);
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 3600))
        .unwrap_or(std::time::UNIX_EPOCH);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_script = name.starts_with("apply_update-") && name.ends_with(".ps1");
        let is_package = name.starts_with("lan-sync-")
            || (name.starts_with("WebView2Loader-") && name.ends_with(".dll"))
            || name.ends_with(".exe.old");
        if !is_script && !is_package {
            continue;
        }
        // 脚本：10 分钟后清理；下载包/回滚残留：24 小时后清理。
        let limit = if is_script { recent } else { cutoff };
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .map(|modified| modified < limit)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    fn sample() -> ApplyParams {
        ApplyParams {
            target: PathBuf::from(r"D:\apps\LanSync.exe"),
            new_exe: PathBuf::from(r"D:\data\update\lan-sync-2.0.1.exe"),
            new_loader: None,
            data_dir: PathBuf::from(r"D:\data"),
            mode: "console".to_string(),
            restart_argv: vec!["run".to_string(), "--background".to_string()],
            ui_port: 8787,
            sibling: Some(PathBuf::from(r"D:\apps\lan-sync.exe")),
            pid: 1234,
            version: "2.0.1".to_string(),
            device_id: "a".repeat(32),
            wait_seconds: 90,
        }
    }

    #[test]
    fn script_quotes_and_has_bom() {
        let params = sample();
        let script = build_script(&params);
        assert!(script.contains("$target = 'D:\\apps\\LanSync.exe'"));
        assert!(script.contains("$restartArgs = @('run','--background')"));
        assert!(script.contains("sc.exe stop LanSync"));
        assert!(script.contains("$version = '2.0.1'"));
        assert!(script.contains("$waitSeconds = 90"));
        assert!(status_path(Path::new(r"D:\data")).ends_with("apply-status.json"));
    }

    #[test]
    fn ps_quote_doubles_single_quotes() {
        assert_eq!(ps_quote("O'Brien"), "'O''Brien'");
    }

    #[test]
    fn script_handles_loader_when_provided() {
        let mut params = sample();
        params.new_loader = Some(PathBuf::from(r"D:\data\update\WebView2Loader-2.0.1.dll"));
        let script = build_script(&params);
        assert!(script.contains("$newLoader = 'D:\\data\\update\\WebView2Loader-2.0.1.dll'"));
        assert!(script.contains("WebView2Loader.dll"));
        assert!(script.contains("Restore-Loader"));
        assert!(script.contains("Clean-Loader"));
    }

    #[test]
    fn script_syncs_sums_honest_rollback_and_self_clean() {
        let script = build_script(&sample());
        assert!(script.contains("function Write-Sums"));
        assert!(script.contains("function Restore-Exe"));
        assert!(script.contains("function Remove-ScriptSelf"));
        assert!(
            script.matches("Write-Sums\n").count() >= 5,
            "成功与回滚分支都应刷新 SHA256SUMS.txt，实际：\n{script}"
        );
        assert!(
            script.contains("Get-FileHash -LiteralPath $targetL"),
            "Restore-Exe 必须核对回滚后的 exe 哈希与备份一致才算成功"
        );
        assert!(script.contains("12; $i++") || script.contains("$i -lt 12"));
        assert!(script.contains("sc stop before rollback"));
        assert!(script.contains("自动恢复旧版本未完全成功"));
        assert!(
            !script.contains("Start-Sleep -Seconds 3\nif (Test-NewApp)"),
            "服务分支不得再只等 3 秒单次检查"
        );
    }

    #[test]
    fn cleanup_stale_handles_loader_temp_dlls_and_old_scripts() {
        let root = crate::testutil::test_dir("appupdate-cleanup");
        let dir = root.join("update");
        std::fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now();
        let old_script_t = now - Duration::from_secs(3600);
        let old_pkg_t = now - Duration::from_secs(25 * 3600);
        let cases: Vec<(&str, std::time::SystemTime, bool)> = vec![
            ("apply_update-111-1.ps1", old_script_t, false),
            ("apply_update-222-2.ps1", now, true),
            ("lan-sync-2.0.1.exe", old_pkg_t, false),
            ("WebView2Loader-2.0.1.dll", old_pkg_t, false),
            ("WebView2Loader-2.0.2.dll", now, true),
            ("lan-sync.exe.old", old_pkg_t, false),
            ("WebView2Loader.dll", old_pkg_t, true),
            ("apply.log", old_pkg_t, true),
            ("apply-status.json", old_pkg_t, true),
        ];
        for (name, mtime, _) in &cases {
            let p = dir.join(name);
            std::fs::write(&p, b"test").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(*mtime))
                .unwrap();
        }
        cleanup_stale(&dir);
        for (name, _, keep) in &cases {
            assert_eq!(
                dir.join(name).exists(),
                *keep,
                "文件 {name} 的保留/清理预期不符"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn script_aborts_when_old_process_never_exits() {
        let script = build_script(&sample());
        // 超时分支必须在动任何文件之前退出。
        assert!(script.contains("if (-not $oldGone)"));
        assert!(script.contains("更新取消"));
        assert!(script.contains("exit 1"));
        let abort = script.find("if (-not $oldGone)").unwrap();
        let replace = script
            .find("Move-Item -LiteralPath $targetL -Destination $backupL")
            .unwrap();
        assert!(abort < replace, "旧进程未退出时必须先中止，不能继续替换");
    }

    #[test]
    fn script_verifies_version_identity_not_just_port() {
        let script = build_script(&sample());
        assert!(script.contains("Test-NewApp"));
        assert!(script.contains("$h.version -ne $version"));
        assert!(script.contains("$h.device_id -ne $deviceId"));
        assert!(script.contains("$h.app -ne 'LanSync'"));
        assert!(!script.contains("-WindowStyle Hidden"), "重新启动新版本不能用隐藏窗口");
    }

    #[test]
    fn script_service_cancel_and_loader_backup_are_safe() {
        let mut params = sample();
        params.mode = "service".to_string();
        params.new_loader = Some(PathBuf::from(r"D:\data\update\WebView2Loader-2.0.1.dll"));
        let script = build_script(&params);
        let cancel_start = script.find("if (-not $oldGone)").unwrap();
        let cancel_block = &script[cancel_start..script.find("Log 'old process gone'").unwrap()];
        assert!(
            cancel_block.contains("if ($mode -eq 'service') { Restart-Old }"),
            "服务取消更新后必须仅在 service 模式重拉服务，非服务模式不得多拉起进程：\n{cancel_block}"
        );
        assert!(script.contains("$loaderBakOk = $false"));
        assert!(script.contains("if (-not $loaderBakOk)"));
        assert!(script.contains("restore loader retry"));
        assert!(script.contains("$script:loaderExisted"));
        assert!(script.contains("$script:startedIds -contains $hpid"));
        assert!(script.contains("Get-ServicePid"));
    }

    #[test]
    fn failure_status_is_written_before_restarting_old_version() {
        let script = build_script(&sample());
        // 回滚后重启的旧版本要靠 apply-status.json 得知“更新失败”，所以必须先落状态再启动。
        let branch_start = script
            .find("Log 'new version failed to start, rolling back'")
            .unwrap();
        let branch = &script[branch_start..];
        let finish = branch
            .find("Finish $false '启动失败' '新版本未能自动启动")
            .unwrap();
        let restart = branch.find("Start-App").unwrap();
        assert!(
            finish < restart,
            "必须先写入失败状态再重启旧版本，启动后的实例才能提示失败原因"
        );
    }

    /// 真实端到端：生成脚本 → 启动真实旧进程 → 跑 PowerShell → 核对新版本与状态文件。
    /// 手动跑：cargo build && cargo test appupdate::tests::apply_script_end_to_end -- --ignored --nocapture
    #[test]
    #[ignore = "真实进程 + PowerShell 端到端，手动执行"]
    fn apply_script_end_to_end() {
        let debug_exe = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("lan-sync.exe");
        assert!(debug_exe.exists(), "先 cargo build 生成 debug/lan-sync.exe");

        // 场景 A：旧进程正常退出 → 替换 → 新版本（同版本号）启动并写入成功状态。
        let normal = run_apply_case(&debug_exe, "normal", true, 30);
        assert!(normal.ok, "正常更新应成功：{normal:?}");
        assert_eq!(normal.version.as_deref(), Some(crate::VERSION));
        assert!(
            normal.status.as_deref().is_some_and(|detail| detail.contains("已启动")),
            "成功状态详情应说明新版本已启动：{normal:?}"
        );

        // 场景 B：旧进程一直不退 → 脚本必须取消且不改动程序文件。
        let stuck = run_apply_case(&debug_exe, "old-stuck", false, 2);
        assert!(!stuck.ok, "旧进程未退出时不得报告成功：{stuck:?}");
        assert!(
            stuck.phase.as_deref().is_some_and(|phase| phase.contains("更新取消")),
            "状态文件应记录更新取消：{stuck:?}"
        );
        assert!(stuck.target_unchanged, "取消更新时不得改动程序文件");
    }

    #[derive(Debug)]
    struct ApplyCaseResult {
        ok: bool,
        status: Option<String>,
        phase: Option<String>,
        version: Option<String>,
        target_unchanged: bool,
    }

    fn run_apply_case(
        debug_exe: &Path,
        name: &str,
        old_exits: bool,
        wait_seconds: u32,
    ) -> ApplyCaseResult {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let root = crate::testutil::test_dir(&format!("appupdate-e2e-{name}"));
        let data_dir = root.join("data");
        std::fs::create_dir_all(data_dir.join("update")).unwrap();
        let target = root.join("lan-sync-test.exe");
        std::fs::copy(debug_exe, &target).unwrap();
        let new_exe = data_dir.join("update").join(format!("lan-sync-{}.exe", crate::VERSION));
        std::fs::copy(debug_exe, &new_exe).unwrap();
        // WebView2Loader.dll 必须放真实 PE DLL：放不存在或放文本假文件会让进程加载阶段 0xC0000135 直接退出。
        let real_loader = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("WebView2Loader.dll");
        assert!(real_loader.exists(), "先 cargo build 生成 target/debug/WebView2Loader.dll");
        std::fs::copy(&real_loader, root.join("WebView2Loader.dll")).unwrap();
        let new_loader = data_dir.join("update").join("WebView2Loader-e2e.dll");
        std::fs::copy(&real_loader, &new_loader).unwrap();
        let expected_loader_hash = crate::updater::sha256_file(&new_loader).unwrap();
        let expected_exe_hash = crate::updater::sha256_file(&new_exe).unwrap();
        let original_hash = crate::updater::sha256_file(&target).unwrap();

        let ui_port = crate::util::free_tcp_port().unwrap() as i64;
        let sync_port = crate::util::free_tcp_port().unwrap() as i64;
        let device_id = if name == "normal" { "a" } else { "b" }.repeat(32);
        let cfg = serde_json::json!({
            "device_id": device_id,
            "device_name": "更新端到端",
            "cluster_secret": "e2e-update-secret",
            "ui_token": "e2e-update-token",
            "sync_port": sync_port,
            "ui_port": ui_port,
            "multicast_port": 0,
            "discovery_enabled": false,
            "scan_interval": 5.0,
            "folders": [],
            "manual_peers": [],
        });
        std::fs::write(
            data_dir.join("config.json"),
            serde_json::to_vec_pretty(&cfg).unwrap(),
        )
        .unwrap();

        let mut old = Command::new(&target)
            .args([
                "run",
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--no-tray",
                "--no-browser",
                "--no-discovery",
            ])
            .stdout(Stdio::from(std::fs::File::create(root.join("old-stdout.log")).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(root.join("old-stderr.log")).unwrap()))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let old_pid = old.id();
        let hello_deadline = Instant::now() + Duration::from_secs(20);
        let mut hello: Option<serde_json::Value> = None;
        while Instant::now() < hello_deadline {
            hello = http_hello(ui_port as u16);
            if hello.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if hello.is_none() {
            let err_log = std::fs::read_to_string(root.join("old-stderr.log")).unwrap_or_default();
            panic!("旧进程未能在 20 秒内启动；stderr={err_log}");
        }

        let params = ApplyParams {
            target: target.clone(),
            new_exe,
            new_loader: Some(new_loader.clone()),
            data_dir: data_dir.clone(),
            mode: "console".to_string(),
            restart_argv: vec![
                "run".into(),
                "--data-dir".into(),
                data_dir.to_string_lossy().into_owned(),
                "--no-tray".into(),
                "--no-browser".into(),
                "--no-discovery".into(),
                "--wait-lock".into(),
            ],
            ui_port,
            sibling: None,
            pid: old_pid,
            version: crate::VERSION.to_string(),
            device_id: device_id.clone(),
            wait_seconds,
        };
        let script_path = root.join("apply.ps1");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(build_script(&params).as_bytes());
        std::fs::write(&script_path, bytes).unwrap();

        // 场景 A 让旧进程自行退出：走 /api/quit（真实更新走的也是 request_quit）。
        if old_exits {
            let _ = http_quit(ui_port as u16, "e2e-update-token");
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline && old.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(200));
            }
            if old.try_wait().ok().flatten().is_none() {
                let _ = old.kill();
                let _ = old.wait();
                panic!("旧进程收不到 /api/quit，无法验证更新脚本");
            }
        }

        let output = Command::new(crate::util::system_tool(
            "WindowsPowerShell/v1.0/powershell.exe",
            "powershell.exe",
        ))
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();

        let status_value = read_status(&data_dir);
        let status = status_value.as_ref().and_then(|value| {
            value
                .get("detail")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        let phase = status_value.as_ref().and_then(|value| {
            value
                .get("phase")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        let version = if old_exits {
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut hello = None;
            while Instant::now() < deadline {
                hello = http_hello(ui_port as u16);
                if hello.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if hello.is_some() {
                let _ = http_quit(ui_port as u16, "e2e-update-token");
            }
            hello
                .and_then(|value| value.get("version").and_then(|v| v.as_str()).map(|s| s.to_string()))
        } else {
            None
        };
        let target_unchanged = crate::updater::sha256_file(&target).ok().as_deref() == Some(original_hash.as_str());
        if old_exits
            && status_value
                .as_ref()
                .and_then(|v| v.get("ok"))
                .and_then(|v| v.as_bool())
                == Some(true)
        {
            let loader_now_hash = crate::updater::sha256_file(&root.join("WebView2Loader.dll")).unwrap();
            assert_eq!(loader_now_hash, expected_loader_hash, "更新后 WebView2Loader.dll 应为新文件");
            assert!(!new_loader.exists(), "临时下载的 loader 应被 Clean-Loader 清理");
            assert!(!script_path.exists(), "更新完成后脚本应自删");
            let sums = std::fs::read_to_string(root.join("SHA256SUMS.txt"))
                .expect("更新后必须生成与当前文件匹配的 SHA256SUMS.txt");
            let exe_hash = crate::updater::sha256_file(&target).unwrap();
            assert_eq!(exe_hash, expected_exe_hash);
            let loader_hash = loader_now_hash;
            assert!(
                sums.contains(&format!("{exe_hash}  lan-sync-test.exe")),
                "SHA256SUMS 必须含新 exe 哈希：{sums}"
            );
            assert!(
                sums.contains(&format!("{loader_hash}  WebView2Loader.dll")),
                "SHA256SUMS 必须含新 DLL 哈希：{sums}"
            );
        }

        // 清理：旧进程（B 场景仍在）、以及脚本可能拉起的进程。
        if old.try_wait().ok().flatten().is_none() {
            let _ = old.kill();
        }
        let _ = old.wait();
        stop_listener(ui_port as u16);
        stop_listener(sync_port as u16);

        eprintln!(
            "[{name}] rc={:?} status={status:?} phase={phase:?} version={version:?} target_unchanged={target_unchanged}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        ApplyCaseResult {
            ok: status_value
                .as_ref()
                .and_then(|value| value.get("ok").and_then(|v| v.as_bool()))
                .unwrap_or(false),
            status,
            phase,
            version,
            target_unchanged,
        }
    }

    fn http_hello(port: u16) -> Option<serde_json::Value> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(800))
            .build();
        let response = agent
            .get(&format!("http://127.0.0.1:{port}/api/hello"))
            .call()
            .ok()?;
        response.into_json().ok()
    }

    fn http_quit(port: u16, token: &str) -> bool {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(800))
            .build();
        agent
            .post(&format!("http://127.0.0.1:{port}/api/quit?t={token}"))
            .call()
            .is_ok()
    }

    /// 按端口找到监听进程，核对进程名后结束（只用于本测试自己拉起的实例）。
    fn stop_listener(port: u16) {
        use std::io::{BufRead, BufReader};
        let output = Command::new("netstat").args(["-ano"]).output();
        let Ok(output) = output else { return };
        for line in BufReader::new(output.stdout.as_slice()).lines().flatten() {
            if line.contains(&format!("127.0.0.1:{port}")) && line.contains("LISTENING") {
                if let Some(pid) = line.split_whitespace().last() {
                    let script = format!(
                        "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; \
                         if ($p -and $p.ProcessName -eq 'lan-sync-test') {{ Stop-Process -Id {pid} -Force }}"
                    );
                    let _ = Command::new("powershell")
                        .args(["-NoProfile", "-Command", &script])
                        .output();
                }
            }
        }
    }


    #[test]
    fn fix_loader_restore_checks_original_hash_before_declaring_failure() {
        let script = build_script(&sample());
        assert!(script.contains("$script:loaderOrigHash ="), "脚本启动时应记录原 loader SHA256");
        assert!(script.contains("if ($origOk) { return $true }"), "目标哈希等于原文件时必须判恢复成功");
        assert!(script.contains("if ($script:loaderExisted) { return $false }"), "原文件真丢失且哈希不符仍不得谎报成功");
    }

}
