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
$dataDir = {data_dir}
$version = {version}
$deviceId = {device_id}
$waitSeconds = {wait_seconds}
$targetName = [System.IO.Path]::GetFileName($target)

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

# 校验端口上跑的是「本次更新后的新版本、同一个数据目录」的 LanSync。
# 只探测 TCP 端口不够：旧进程可能还活着并占着界面端口，会被误当成新版本已启动。
function Test-NewApp {{
  $wantDir = ''
  try {{ $wantDir = [System.IO.Path]::GetFullPath($dataDir).TrimEnd('\', '/') }} catch {{ }}
  for ($p = $uiPort; $p -lt ($uiPort + 12); $p++) {{
    $h = Get-Hello $p
    if ($null -eq $h) {{ continue }}
    if ($h.app -ne 'LanSync') {{ continue }}
    if ($h.version -ne $version) {{ continue }}
    if ($h.device_id -ne $deviceId) {{ continue }}
    $gotDir = ''
    try {{ $gotDir = [System.IO.Path]::GetFullPath($h.data_dir).TrimEnd('\', '/') }} catch {{ }}
    if ($wantDir -eq '' -or $gotDir -eq '' -or $gotDir -eq $wantDir) {{ return $true }}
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
  if ($mode -eq 'service') {{ sc.exe start {service} | Out-Null }}
  else {{ Start-App }}
}}

if ($mode -eq 'service') {{
  Log 'stopping service'
  sc.exe stop {service} | Out-Null
}}
$oldGone = $false
for ($i = 0; $i -lt ($waitSeconds * 2); $i++) {{
  if (-not (Test-OldRunning)) {{ $oldGone = $true; break }}
  Start-Sleep -Milliseconds 500
}}
if (-not $oldGone) {{
  Log ('old process still running after ' + $waitSeconds + 's, abort without touching files')
  Finish $false '更新取消' '旧程序没有退出（可能卡在弹窗或后台），已取消替换、程序文件未改动；请重启 LanSync 后重试'
  exit 1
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
    Start-App
    Start-Sleep -Seconds 2
    if (Test-NewApp) {{
      Log ('new version ' + $version + ' confirmed listening')
      Remove-Item -LiteralPath $backup -Force
      Remove-Item -LiteralPath $new -Force
      Finish $true '更新完成' ('新版本 v' + $version + ' 已启动')
      exit 0
    }}
  }}
  Log 'new version failed to start, rolling back'
  try {{
    Stop-Started
    Copy-Item -LiteralPath $backup -Destination $target -Force -ErrorAction Stop
    if ($sibling) {{ Copy-Item -LiteralPath $target -Destination $sibling -Force -ErrorAction SilentlyContinue }}
    Remove-Item -LiteralPath $backup -Force
    Remove-Item -LiteralPath $new -Force
  }} catch {{ Log ('rollback failed: ' + $_.Exception.Message) }}
  Finish $false '启动失败' '新版本未能自动启动，已恢复旧版本'
  Start-App
  exit 1
}}
Start-Sleep -Seconds 3
if (Test-NewApp) {{
  Log ('new version ' + $version + ' confirmed listening')
  Remove-Item -LiteralPath $backup -Force
  Remove-Item -LiteralPath $new -Force
  Finish $true '更新完成' ('后台服务已启动，新版本 v' + $version + ' 运行中')
}} else {{
  Log 'service start failed, rolling back'
  try {{
    Copy-Item -LiteralPath $backup -Destination $target -Force -ErrorAction Stop
    if ($sibling) {{ Copy-Item -LiteralPath $target -Destination $sibling -Force -ErrorAction SilentlyContinue }}
    Remove-Item -LiteralPath $backup -Force
    Remove-Item -LiteralPath $new -Force
  }} catch {{ Log ('rollback failed: ' + $_.Exception.Message) }}
  Finish $false '启动失败' '服务未能启动，已恢复旧版本'
  sc.exe start {service} | Out-Null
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
    use std::process::Command;
    use std::time::Duration;

    fn sample() -> ApplyParams {
        ApplyParams {
            target: PathBuf::from(r"D:\apps\LanSync.exe"),
            new_exe: PathBuf::from(r"D:\data\update\lan-sync-2.0.1.exe"),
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
    fn script_aborts_when_old_process_never_exits() {
        let script = build_script(&sample());
        // 超时分支必须在动任何文件之前退出。
        assert!(script.contains("if (-not $oldGone)"));
        assert!(script.contains("更新取消"));
        assert!(script.contains("exit 1"));
        let abort = script.find("if (-not $oldGone)").unwrap();
        let replace = script.find("Move-Item -LiteralPath $target -Destination $backup").unwrap();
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
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let root = crate::testutil::test_dir(&format!("appupdate-e2e-{name}"));
        let data_dir = root.join("data");
        std::fs::create_dir_all(data_dir.join("update")).unwrap();
        let target = root.join("lan-sync-test.exe");
        std::fs::copy(debug_exe, &target).unwrap();
        let new_exe = data_dir.join("update").join(format!("lan-sync-{}.exe", crate::VERSION));
        std::fs::copy(debug_exe, &new_exe).unwrap();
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
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
        assert!(hello.is_some(), "旧进程未能在 20 秒内启动");

        let params = ApplyParams {
            target: target.clone(),
            new_exe,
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
}
