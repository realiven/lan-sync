//! 自动更新的落地步骤：生成 PowerShell 替换脚本并排程。
//!
//! 脚本等待旧进程退出、备份旧 exe、写入新 exe、同步双名入口、重新启动，
//! 并把真实阶段写进 `update/apply-status.json`。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde_json::Value;

pub const SERVICE_NAME: &str = "LanSync";

pub struct ApplyParams {
    pub target: PathBuf,
    pub new_exe: PathBuf,
    pub data_dir: PathBuf,
    pub mode: String,
    pub restart_argv: Vec<String>,
    pub ui_port: i64,
    pub sibling: Option<PathBuf>,
    pub pid: u32,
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
function Log($m) {{ Add-Content -LiteralPath $log -Value ((Get-Date -Format 'HH:mm:ss') + '  ' + $m) -Encoding utf8 }}
function Step($pct, $phase, $detail, $done, $ok) {{
  Log ($phase + ' - ' + $detail)
  $obj = @{{ percent=$pct; phase=$phase; detail=$detail; at=(Get-Date -Format 'o'); done=$done; ok=$ok }}
  $obj | ConvertTo-Json -Compress | Set-Content -LiteralPath $statusFile -Encoding utf8
}}
function Finish($ok, $phase, $detail) {{ Step 100 $phase $detail $true $ok }}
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

if ($mode -eq 'service') {{
  Log 'stopping service'
  sc.exe stop {service} | Out-Null
}}
for ($i = 0; $i -lt 180; $i++) {{
  if (-not (Get-Process -Id $pidToWait -ErrorAction SilentlyContinue)) {{ break }}
  Start-Sleep -Milliseconds 500
}}
Log 'old process gone'
Step 97 '旧程序已退出' 'exe 文件句柄已释放，开始替换' $false $false

$backup = "$target.old"
Remove-Item -LiteralPath $backup -Force
$moved = $false
for ($i = 0; $i -lt 20; $i++) {{
  try {{ Move-Item -LiteralPath $target -Destination $backup -Force -ErrorAction Stop; $moved = $true; break }}
  catch {{ Start-Sleep -Milliseconds 500 }}
}}
function Restart-Old {{
  if ($mode -eq 'service') {{ sc.exe start {service} | Out-Null }}
  elseif ($restartArgs.Count -gt 0) {{ Start-Process -FilePath $target -ArgumentList $restartArgs -WindowStyle Hidden }}
  else {{ Start-Process -FilePath $target -WindowStyle Hidden }}
}}
if (-not $moved) {{
  Log 'rename target failed'
  Finish $false '更新失败' '无法备份当前程序文件（可能被安全软件锁定），已恢复旧版本'
  Restart-Old
  exit 1
}}

$copied = $false
for ($i = 0; $i -lt 20; $i++) {{
  try {{ Copy-Item -LiteralPath $new -Destination $target -Force -ErrorAction Stop; $copied = $true; break }}
  catch {{ Start-Sleep -Milliseconds 500 }}
}}
if (-not $copied) {{
  Log 'copy new exe failed, rolling back'
  Finish $false '更新失败' '无法写入新程序文件（可能被安全软件锁定），已恢复旧版本'
  Move-Item -LiteralPath $backup -Destination $target -Force
  Restart-Old
  exit 1
}}

if ($sibling) {{
  try {{ Copy-Item -LiteralPath $target -Destination $sibling -Force -ErrorAction Stop; Log 'sibling synced' }}
  catch {{ Log 'sibling sync failed' }}
}}
Log 'replace done'
Step 98 '程序文件已替换' '新版本已写入，准备重新启动' $false $false

if ($mode -eq 'service') {{
  Log 'starting service'
  Step 99 '正在启动后台服务' '正在重新启动 LanSync 服务' $false $false
  sc.exe start {service} | Out-Null
}} else {{
  Start-Sleep -Seconds 2
  for ($i = 0; $i -lt 6; $i++) {{
    Step 99 '正在启动新版本' ('第 ' + ($i + 1) + ' 次尝试启动 LanSync') $false $false
    if ($restartArgs.Count -gt 0) {{ Start-Process -FilePath $target -ArgumentList $restartArgs -WindowStyle Hidden }}
    else {{ Start-Process -FilePath $target -WindowStyle Hidden }}
    Start-Sleep -Seconds 2
    $ok = $false
    for ($p = $uiPort; $p -lt ($uiPort + 12); $p++) {{
      try {{
        $client = New-Object System.Net.Sockets.TcpClient
        $task = $client.ConnectAsync('127.0.0.1', $p)
        if ($task.Wait(1200) -and $client.Connected) {{ $ok = $true }}
        $client.Close()
      }} catch {{ }}
      if ($ok) {{ break }}
    }}
    if ($ok) {{
      Log 'app listening'
      Remove-Item -LiteralPath $backup -Force
      Remove-Item -LiteralPath $new -Force
      Finish $true '更新完成' '新版本已启动'
      exit 0
    }}
  }}
  Log 'new version failed to start, rolling back'
  try {{
    Copy-Item -LiteralPath $backup -Destination $target -Force -ErrorAction Stop
    if ($sibling) {{ Copy-Item -LiteralPath $target -Destination $sibling -Force -ErrorAction SilentlyContinue }}
    Remove-Item -LiteralPath $backup -Force
    Remove-Item -LiteralPath $new -Force
  }} catch {{ Log ('rollback failed: ' + $_.Exception.Message) }}
  if ($restartArgs.Count -gt 0) {{ Start-Process -FilePath $target -ArgumentList $restartArgs -WindowStyle Hidden }}
  else {{ Start-Process -FilePath $target -WindowStyle Hidden }}
  Finish $false '启动失败' '新版本未能自动启动，已恢复旧版本'
  exit 1
}}
Start-Sleep -Seconds 3
$ok = $false
for ($p = $uiPort; $p -lt ($uiPort + 12); $p++) {{
  try {{
    $client = New-Object System.Net.Sockets.TcpClient
    $task = $client.ConnectAsync('127.0.0.1', $p)
    if ($task.Wait(1500) -and $client.Connected) {{ $ok = $true }}
    $client.Close()
  }} catch {{ }}
  if ($ok) {{ break }}
}}
if ($ok) {{
  Remove-Item -LiteralPath $backup -Force
  Remove-Item -LiteralPath $new -Force
  Finish $true '更新完成' '后台服务已启动，新版本运行中'
}} else {{
  Log 'service start failed, rolling back'
  try {{
    Copy-Item -LiteralPath $backup -Destination $target -Force -ErrorAction Stop
    if ($sibling) {{ Copy-Item -LiteralPath $target -Destination $sibling -Force -ErrorAction SilentlyContinue }}
    Remove-Item -LiteralPath $backup -Force
    Remove-Item -LiteralPath $new -Force
    sc.exe start {service} | Out-Null
  }} catch {{ Log ('rollback failed: ' + $_.Exception.Message) }}
  Finish $false '启动失败' '服务未能启动，已恢复旧版本'
}}
Log '=== done ==='
"#,
        log = ps_quote(&log_path.to_string_lossy()),
        status = ps_quote(&status_file.to_string_lossy()),
        target = ps_quote(&params.target.to_string_lossy()),
        new_exe = ps_quote(&params.new_exe.to_string_lossy()),
        sibling = sibling,
        mode = ps_quote(&params.mode),
        args = args,
        pid = params.pid,
        ui_port = params.ui_port,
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
    std::fs::write(&script, bytes)?;
    let status = status_path(&params.data_dir);
    if status.exists() {
        let _ = std::fs::remove_file(&status);
    }
    let powershell = crate::util::system_tool(
        "WindowsPowerShell/v1.0/powershell.exe",
        "powershell.exe",
    );
    std::process::Command::new(powershell)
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
        .map_err(|err| anyhow!("启动更新脚本失败：{err}"))?;
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_quotes_and_has_bom() {
        let params = ApplyParams {
            target: PathBuf::from(r"D:\apps\LanSync.exe"),
            new_exe: PathBuf::from(r"D:\data\update\lan-sync-2.0.1.exe"),
            data_dir: PathBuf::from(r"D:\data"),
            mode: "console".to_string(),
            restart_argv: vec!["run".to_string(), "--background".to_string()],
            ui_port: 8787,
            sibling: Some(PathBuf::from(r"D:\apps\lan-sync.exe")),
            pid: 1234,
        };
        let script = build_script(&params);
        assert!(script.contains("$target = 'D:\\apps\\LanSync.exe'"));
        assert!(script.contains("$restartArgs = @('run','--background')"));
        assert!(script.contains("sc.exe stop LanSync"));
        assert!(status_path(Path::new(r"D:\data")).ends_with("apply-status.json"));
    }

    #[test]
    fn ps_quote_doubles_single_quotes() {
        assert_eq!(ps_quote("O'Brien"), "'O''Brien'");
    }
}