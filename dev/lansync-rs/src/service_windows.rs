//! Windows 服务：注册/卸载/启停/状态，以及 SCM 服务宿主。
//!
//! 服务名固定 `LanSync`（与旧安装一致，改名会失联）；数据目录默认
//! 程序所在目录的 `data\`（与便携运行一致，不写到程序目录以外）。注册需要管理员权限。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_EXISTS, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceConfigW,
    QueryServiceStatus, QUERY_SERVICE_CONFIGW,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SC_ACTION, SC_ACTION_RESTART,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

use crate::config::Config;
use crate::logging;
use crate::orchestrator::Orchestrator;
use crate::util::InstanceLock;
use crate::web::WebUI;

pub const SERVICE_NAME: &str = "LanSync";
const SERVICE_DISPLAY_NAME: &str = "LanSync 局域网文件夹同步";
const SERVICE_DESCRIPTION: &str = "在局域网内自动同步指定文件夹，支持冲突隔离与删除回收。";

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static STOP_EVENT: AtomicIsize = AtomicIsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

pub fn service_installed() -> bool {
    open_service(SERVICE_QUERY_STATUS).is_ok()
}

fn open_service(access: u32) -> Result<*mut c_void> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            let code = GetLastError();
            if code == 5 {
                return Err(anyhow!("打开服务管理器失败：权限不足（需要管理员权限）"));
            }
            return Err(anyhow!("打开服务管理器失败（错误码 {code}）"));
        }
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(scm, name.as_ptr(), access);
        CloseServiceHandle(scm);
        if service.is_null() {
            let code = GetLastError();
            // ERROR_SERVICE_DOES_NOT_EXIST = 1060
            if code == 1060 {
                return Err(anyhow!("服务 {SERVICE_NAME} 未安装"));
            }
            if code == 5 {
                return Err(anyhow!("打开服务 {SERVICE_NAME} 失败：权限不足（需要管理员权限）"));
            }
            return Err(anyhow!("打开服务 {SERVICE_NAME} 失败（错误码 {code}）"));
        }
        Ok(service)
    }
}

pub fn status() -> String {
    let Ok(service) = open_service(SERVICE_QUERY_STATUS) else {
        return "未安装".to_string();
    };
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    let ok = unsafe { QueryServiceStatus(service, &mut status) };
    unsafe {
        CloseServiceHandle(service);
    }
    if ok == 0 {
        return "查询失败".to_string();
    }
    match status.dwCurrentState {
        SERVICE_RUNNING => "运行中".to_string(),
        SERVICE_STOPPED => "已停止".to_string(),
        SERVICE_START_PENDING => "启动中".to_string(),
        SERVICE_STOP_PENDING => "停止中".to_string(),
        other => format!("未知状态({other})"),
    }
}

pub fn start_service() -> Result<String> {
    let service = open_service(SERVICE_START | SERVICE_QUERY_STATUS)?;
    let data_dir = service_data_dir();
    let _ = std::fs::remove_file(
        data_dir
            .join("logs")
            .join("service-start-error.txt"),
    );
    unsafe {
        let started = StartServiceW(service, 0, std::ptr::null());
        if started == 0 {
            let code = GetLastError();
            if code != ERROR_SERVICE_ALREADY_RUNNING {
                CloseServiceHandle(service);
                return Err(anyhow!("启动服务失败（错误码 {code}）"));
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        while std::time::Instant::now() < deadline {
            if QueryServiceStatus(service, &mut status) != 0 {
                if status.dwCurrentState == SERVICE_RUNNING
                    || status.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let state = status.dwCurrentState;
        let exit_code = status.dwWin32ExitCode;
        let service_code = status.dwServiceSpecificExitCode;
        CloseServiceHandle(service);
        if state != SERVICE_RUNNING {
            let detail = service_start_error_detail(&status);
            if exit_code == ERROR_SERVICE_SPECIFIC_ERROR {
                return Err(anyhow!(
                    "服务启动未完成（当前状态码：{state}，服务退出码：{service_code}）{detail}"
                ));
            }
            return Err(anyhow!("服务启动未完成（当前状态码：{state}）{detail}"));
        }
    }
    Ok(status())
}

/// 读取服务启动失败时落盘的原因，拼进 start 命令的报错里（服务无控制台，只能落盘）。
fn service_start_error_detail(status: &SERVICE_STATUS) -> String {
    let path = service_data_dir()
        .join("logs")
        .join("service-start-error.txt");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.trim();
        if !text.is_empty() && status.dwCurrentState != SERVICE_RUNNING {
            return format!("：{text}");
        }
    }
    String::new()
}

/// 安装时写入服务 binPath 的 `--data-dir`（可能不是程序目录下的 data\）。
///
/// `start`/`stop` 命令与错误详情必须读同一个目录，否则自定义数据目录的安装
/// 失败原因会写到别处、`start` 只看到通用错误。
fn service_data_dir() -> PathBuf {
    service_bin_path()
        .and_then(|command| parse_data_dir_arg(&command))
        .unwrap_or_else(crate::util::portable_data_dir)
}

fn service_bin_path() -> Option<String> {
    let service = open_service(SERVICE_QUERY_CONFIG).ok()?;
    unsafe {
        let mut needed = 0u32;
        QueryServiceConfigW(service, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseServiceHandle(service);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let config = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
        let ok = QueryServiceConfigW(service, config, needed, &mut needed);
        CloseServiceHandle(service);
        if ok == 0 {
            return None;
        }
        let ptr = (*config).lpBinaryPathName;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)))
    }
}

/// 从服务命令行解析 `--data-dir`：支持带引号（含空格）与不带引号两种写法。
fn parse_data_dir_arg(command: &str) -> Option<PathBuf> {
    let chars: Vec<char> = command.chars().collect();
    let needle: Vec<char> = "--data-dir".chars().collect();
    let mut i = 0usize;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            // 必须是独立参数：前一个字符是空白或开头，后一个字符是空白或结尾。
            let before_ok = i == 0 || chars[i - 1].is_whitespace();
            let after = i + needle.len();
            let after_ok = after >= chars.len() || chars[after].is_whitespace();
            if before_ok && after_ok {
                let mut j = after;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if j >= chars.len() {
                    return None;
                }
                if chars[j] == '"' {
                    let start = j + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end] != '"' {
                        end += 1;
                    }
                    if end <= chars.len() {
                        return Some(PathBuf::from(chars[start..end].iter().collect::<String>()));
                    }
                    return None;
                }
                let start = j;
                let mut end = j;
                while end < chars.len() && !chars[end].is_whitespace() {
                    end += 1;
                }
                return Some(PathBuf::from(chars[start..end].iter().collect::<String>()));
            }
        }
        i += 1;
    }
    None
}

/// 从服务命令行解析程序所在目录（第一个参数是 exe 路径，支持带引号含空格）。
fn parse_exe_dir_from_bin_path(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
        &rest[..rest.find('"')?]
    } else {
        trimmed.split_whitespace().next()?
    };
    let exe = exe.trim();
    if exe.is_empty() {
        return None;
    }
    Path::new(exe)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
}

/// 卸载时要恢复 ACL 的目录：服务 binPath 指向的真实安装目录与数据目录优先，
/// 再并上当前 exe 目录与回退数据目录（去重）。从其他位置执行卸载或服务已被
/// 手动删除时，仍能恢复安装前收紧过的目录权限。
fn collect_restore_targets(
    bin_path: Option<&str>,
    current_exe: Option<&Path>,
    fallback_data_dir: &Path,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |dir: &Path| {
        let key = dir
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase();
        if !key.is_empty() && seen.insert(key) {
            out.push(dir.to_path_buf());
        }
    };
    if let Some(command) = bin_path {
        if let Some(dir) = parse_exe_dir_from_bin_path(command) {
            push(&dir);
        }
        if let Some(data) = parse_data_dir_arg(command) {
            push(&data);
        }
    }
    if let Some(exe) = current_exe {
        if let Some(dir) = exe.parent() {
            push(dir);
        }
    }
    push(fallback_data_dir);
    out
}

pub fn stop_service() -> Result<String> {
    let service = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)?;
    unsafe {
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        if QueryServiceStatus(service, &mut status) != 0
            && status.dwCurrentState != SERVICE_STOPPED
        {
            let requested = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
            if requested == 0 {
                let code = GetLastError();
                // ERROR_SERVICE_NOT_ACTIVE = 1062：刚好已经停了，继续等待状态即可。
                if code != 1062 {
                    CloseServiceHandle(service);
                    return Err(anyhow!("请求停止服务失败（错误码 {code}）"));
                }
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while std::time::Instant::now() < deadline {
                if QueryServiceStatus(service, &mut status) != 0
                    && status.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        CloseServiceHandle(service);
    }
    let current = status();
    if current != "已停止" && current != "未安装" {
        return Err(anyhow!("停止服务超时（当前状态：{current}）"));
    }
    Ok(current)
}

/// Windows 命令行参数转义：双引号包裹，内部引号与末尾反斜杠按 CommandLineToArgvW 规则处理。
fn quoted_arg(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::from("\"");
    for ch in text.chars() {
        if ch == '"' {
            out.push_str("\\\"");
        } else {
            out.push(ch);
        }
    }
    if text.ends_with('\\') {
        out.push('\\');
    }
    out.push('"');
    out
}

/// 系统服务安装目录的收紧 ACL：SYSTEM / Administrators 完全控制，普通用户只读执行，
/// 禁用继承（防止从上级目录继承到可写权限导致 Service 加载被篡改的 exe/配置）。
pub const SERVICE_DIR_SDDL: &str =
    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

/// 对服务程序/数据目录应用显式收紧 ACL（含已存在的子目录与文件）。
pub fn tighten_directory_acl(path: &Path) -> Result<()> {
    tighten_one_acl(path)?;
    // DACL 的 OICI 继承只对新建项生效；安装前已存在的文件/子目录要递归收紧，
    // 否则普通用户仍可改写旧的 config.json / 日志等。
    tighten_existing_children(path, 0);
    Ok(())
}

fn tighten_one_acl(path: &Path) -> Result<()> {
    let sddl = wide(SERVICE_DIR_SDDL);
    let path_wide = wide(&path.to_string_lossy());
    unsafe {
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let converted = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        );
        if converted == 0 {
            return Err(anyhow!(
                "解析服务目录 ACL 模板失败（错误码 {}）",
                GetLastError()
            ));
        }
        let mut present = 0i32;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut defaulted = 0i32;
        let ok = GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted);
        if ok == 0 || present == 0 || dacl.is_null() {
            let code = GetLastError();
            LocalFree(descriptor);
            return Err(anyhow!("读取 ACL 模板失败（错误码 {code}）"));
        }
        let result = SetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        );
        LocalFree(descriptor);
        if result != 0 {
            return Err(anyhow!(
                "收紧目录权限失败：{}（错误码 {result}）",
                path.display()
            ));
        }
    }
    Ok(())
}

/// 递归收紧目录下已存在的子项 ACL；跳过符号链接（避免递归到外部/成环），限制深度。
fn tighten_existing_children(dir: &Path, depth: u32) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if let Err(e) = tighten_one_acl(&p) {
            crate::logging::warn(
                "lansync.service",
                &format!("收紧 {} 权限失败: {e}", p.display()),
            );
        }
        if meta.is_dir() {
            tighten_existing_children(&p, depth + 1);
        }
    }
}


/// 判断目录是否过宽或属于系统目录（不应被重新收紧 ACL，避免破坏系统/其他程序权限）。
fn is_broad_or_system_dir(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Windows / Program Files 及其子目录由系统管理，跳过 ACL 收紧。
    for key in ["WINDIR", "ProgramFiles", "ProgramFiles(x86)", "SystemRoot"] {
        if let Ok(value) = std::env::var(key) {
            if value.trim().is_empty() {
                continue;
            }
            let root = PathBuf::from(value);
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            if norm == root || norm.starts_with(&root) {
                return true;
            }
        }
    }
    // ProgramData 只有根目录本身过宽；C:\ProgramData\LanSync 这类子目录必须照常收紧 ACL，
    // 否则普通用户可在服务数据目录里预置/替换配置。
    if let Ok(value) = std::env::var("ProgramData") {
        if !value.trim().is_empty() {
            let root = PathBuf::from(value);
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            if norm == root {
                return true;
            }
        }
    }
    false
}

pub fn install(data_dir: &Path) -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("注册 Windows 服务需要管理员权限，请右键以管理员身份运行"));
    }
    // 服务安装会把目录 ACL 收紧成“普通用户只读”。普通用户目录（便携版常见布局）
    // 不接受这种不可逆改动：要么用户改到受保护目录，要么明确知情再继续。
    if crate::util::is_user_writable_path(data_dir) {
        return Err(anyhow!(
            "服务安装会收紧目录权限，数据目录不能放在当前用户可写目录（{}）。\n\
             请把程序与数据目录放到受保护目录（如 C:\\ProgramData\\LanSync 或 \
             C:\\Program Files\\LanSync），或改用 install --user 登录自启。",
            data_dir.display()
        ));
    }
    let exe = std::env::current_exe()?;
    if data_dir.parent().is_none() {
        return Err(anyhow!(
            "数据目录不能是磁盘根目录，请指定单独的数据目录: {}",
            data_dir.display()
        ));
    }
    std::fs::create_dir_all(data_dir)?;
    // 显式收紧数据目录与程序目录权限：Service 以 LocalSystem 运行，目录不能被
    // 普通用户写入，否则同机用户可替换 exe/配置提权。系统目录/盘根已有系统 ACL，
    // 不重复收紧，避免误伤系统权限。
    // 收紧前把原 DACL 记录到 `service-acl-backup.json`，安装失败/卸载时恢复。
    let mut snapshots: Vec<PathBuf> = Vec::new();
    if is_broad_or_system_dir(data_dir) {
        logging::warn(
            "lansync.service",
            &format!("数据目录位于系统目录，沿用系统 ACL: {}", data_dir.display()),
        );
    } else {
        backup_directory_acl(data_dir);
        snapshots.push(data_dir.to_path_buf());
        if let Err(err) = tighten_directory_acl(data_dir) {
            return Err(err);
        }
    }
    if let Some(dir) = exe.parent() {
        if is_broad_or_system_dir(dir) {
            logging::warn(
                "lansync.service",
                &format!("程序目录位于系统目录，沿用系统 ACL: {}", dir.display()),
            );
        } else {
            backup_directory_acl(dir);
            snapshots.push(dir.to_path_buf());
            if let Err(err) = tighten_directory_acl(dir) {
                restore_install_acls(&snapshots);
                return Err(err);
            }
        }
    }
    // 位置命令 `service`（旧版 `--service` 仍兼容）确保入口进入服务分发。
    let bin_path = format!(
        "{} service --data-dir {}",
        quoted_arg(&exe),
        quoted_arg(data_dir)
    );
    let bin_wide = wide(&bin_path);
    let name = wide(SERVICE_NAME);
    let display = wide(SERVICE_DISPLAY_NAME);
    unsafe {
        let scm = OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
        );
        if scm.is_null() {
            return Err(anyhow!("打开服务管理器失败（需要管理员权限）"));
        }
        let mut service = CreateServiceW(
            scm,
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            bin_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        );
        if service.is_null() {
            let code = GetLastError();
            if code != ERROR_SERVICE_EXISTS {
                CloseServiceHandle(scm);
                restore_install_acls(&snapshots);
                return Err(anyhow!("创建服务失败（错误码 {code}）"));
            }
            service = OpenServiceW(scm, name.as_ptr(), SERVICE_ALL_ACCESS);
            if service.is_null() {
                let code = GetLastError();
                CloseServiceHandle(scm);
                restore_install_acls(&snapshots);
                return Err(anyhow!("打开已存在服务失败（错误码 {code}）"));
            }
            if ChangeServiceConfigW(
                service,
                SERVICE_NO_CHANGE,
                SERVICE_AUTO_START,
                SERVICE_NO_CHANGE,
                bin_wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            ) == 0
            {
                let code = GetLastError();
                CloseServiceHandle(service);
                CloseServiceHandle(scm);
                restore_install_acls(&snapshots);
                return Err(anyhow!("更新服务配置失败（错误码 {code}）"));
            }
        }
        let description = wide(SERVICE_DESCRIPTION);
        let mut desc = SERVICE_DESCRIPTIONW {
            lpDescription: description.as_ptr() as *mut u16,
        };
        let _ = ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            &mut desc as *mut _ as *const c_void,
        );
        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 30000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 60000,
            },
        ];
        let mut failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86400,
            lpRebootMsg: std::ptr::null_mut(),
            lpCommand: std::ptr::null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let _ = ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            &mut failure as *mut _ as *const c_void,
        );
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    // 服务注册后立即尝试启动；start_service 成功时已保证状态为 SERVICE_RUNNING，
    // 失败时它自己返回 Err（含中文状态码说明），这里不能再拿中文状态串去比对
    // "RUNNING"——那必然对不上，会把“安装成功且正在运行”误报成“启动失败”。
    if let Err(err) = start_service() {
        // 服务注册成功但启动失败：删除刚注册的服务并恢复原目录权限，
        // 避免留下半安装状态和不可写的用户目录。
        let _ = uninstall_quiet();
        restore_install_acls(&snapshots);
        return Err(err);
    }
    Ok(())
}

/// 删除服务但不做管理员校验/权限恢复（供 install 失败回滚使用）。
fn uninstall_quiet() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(anyhow!("打开服务管理器失败"));
        }
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(
            scm,
            name.as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS | 0x10000,
        );
        if service.is_null() {
            CloseServiceHandle(scm);
            return Ok(());
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        if QueryServiceStatus(service, &mut status) != 0
            && status.dwCurrentState != SERVICE_STOPPED
        {
            ControlService(service, SERVICE_CONTROL_STOP, &mut status);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if QueryServiceStatus(service, &mut status) != 0
                    && status.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        DeleteService(service);
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("卸载 Windows 服务需要管理员权限"));
    }
    // 卸载后恢复安装前的目录权限：安装时把用户目录收紧成“普通用户只读”，
    // 卸载不移交权限会让用户自己无法再写入配置/日志。
    // 必须在删除服务之前读取服务配置：恢复目标按服务实际安装目录与数据目录收集，
    // 而不是只看当前 exe 所在目录（从其他路径执行卸载时也要恢复到位）。
    let bin_path = service_bin_path();
    let current_exe = std::env::current_exe().ok();
    let restore_targets = collect_restore_targets(
        bin_path.as_deref(),
        current_exe.as_deref(),
        &service_data_dir(),
    );
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(anyhow!("打开服务管理器失败"));
        }
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(
            scm,
            name.as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS | 0x10000, // DELETE
        );
        if service.is_null() {
            let code = GetLastError();
            CloseServiceHandle(scm);
            if code == ERROR_SERVICE_DOES_NOT_EXIST {
                // 服务已被手动删除：仍清理快捷方式/自启并恢复安装时收紧的目录 ACL，
                // 不能直接返回导致目录永远停在“普通用户只读”。
                let _ = crate::shortcut::remove();
                remove_user_autostart();
                restore_install_acls(&restore_targets);
                return Ok(());
            }
            return Err(anyhow!("打开服务失败（错误码 {code}）"));
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        if QueryServiceStatus(service, &mut status) != 0
            && status.dwCurrentState != SERVICE_STOPPED
        {
            ControlService(service, SERVICE_CONTROL_STOP, &mut status);
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while std::time::Instant::now() < deadline {
                if QueryServiceStatus(service, &mut status) != 0
                    && status.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            // 服务仍在运行/停止中时不能删除，否则会报告卸载成功而实际残留。
            if status.dwCurrentState != SERVICE_STOPPED {
                CloseServiceHandle(service);
                CloseServiceHandle(scm);
                return Err(anyhow!(
                    "服务停止超时，已取消卸载（请稍后重试或手动停止服务 LanSync）"
                ));
            }
        }
        if DeleteService(service) == 0 {
            let code = GetLastError();
            CloseServiceHandle(service);
            CloseServiceHandle(scm);
            return Err(anyhow!("删除服务失败（错误码 {code}）"));
        }
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    let _ = crate::shortcut::remove();
    remove_user_autostart();
    restore_install_acls(&restore_targets);
    Ok(())
}

/// 记录目录当前 DACL 到 `service-acl-backup.json`（只在本程序自己管理的
/// 数据目录里写；程序目录通常不是我们的数据目录，失败只告警）。
fn backup_directory_acl(dir: &Path) {
    let Ok(dacl_text) = read_directory_dacl(dir) else {
        logging::warn(
            "lansync.service",
            &format!("读取目录权限快照失败：{}", dir.display()),
        );
        return;
    };
    let backup = dir.join("service-acl-backup.json");
    let text = serde_json::json!({
        "version": 1,
        "dacl": dacl_text,
        "created_at": crate::util::now_secs(),
    })
    .to_string();
    if let Err(err) = std::fs::write(&backup, text) {
        logging::warn(
            "lansync.service",
            &format!("写入权限备份失败（{}）：{err}", backup.display()),
        );
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// 读取目录 DACL 的 SDDL 文本（仅 DACL，不含 owner）。
fn read_directory_dacl(path: &Path) -> Result<String> {
    let path_w = wide_path(path);
    unsafe {
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let err = GetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if err != 0 || descriptor.is_null() {
            return Err(anyhow!("读取目录 DACL 失败（错误码 {err}）"));
        }
        let mut text_ptr: windows_sys::core::PWSTR = std::ptr::null_mut();
        let mut text_len = 0u32;
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text_ptr,
            &mut text_len,
        );
        let mut units = 0usize;
        let text = if ok != 0 && !text_ptr.is_null() {
            while *text_ptr.add(units) != 0 {
                units += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(text_ptr, units))
        } else {
            String::new()
        };
        if !text_ptr.is_null() {
            LocalFree(text_ptr as *mut c_void);
        }
        LocalFree(descriptor);
        if text.is_empty() {
            return Err(anyhow!("目录 DACL 为空"));
        }
        Ok(text)
    }
}

/// 恢复安装前记录的目录权限（DACL SDDL 文本；owner 不落盘）。
/// 卸载或安装失败回滚时读回并应用。文件缺失表示该目录未改过 ACL。
fn restore_install_acls(targets: &[PathBuf]) {
    for dir in targets {
        let backup = dir.join("service-acl-backup.json");
        let Ok(text) = std::fs::read_to_string(&backup) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(sddl_text) = value.get("dacl").and_then(|v| v.as_str()) else {
            continue;
        };
        let path_w = wide_path(dir);
        let sddl = wide(sddl_text);
        unsafe {
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            ) == 0
            {
                continue;
            }
            let mut present = 0i32;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut defaulted = 0i32;
            if GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) != 0
                && present != 0
                && !dacl.is_null()
            {
                SetNamedSecurityInfoW(
                    path_w.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null_mut(),
                );
            }
            LocalFree(descriptor);
        }
        let _ = std::fs::remove_file(&backup);
    }
}

// ------------------------------------------------------------------ 登录自启
pub fn set_user_autostart(exe: &Path, data_dir: &Path) -> Result<()> {
    let command = format!(
        "{} --background --data-dir {}",
        quoted_arg(exe),
        quoted_arg(data_dir)
    );
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = wide(SERVICE_NAME);
    let data: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let code = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut key,
        );
        if code != NO_ERROR {
            return Err(anyhow!("打开登录自启注册表失败（错误码 {code}）"));
        }
        let code = RegSetValueExW(
            key,
            value_name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
        RegCloseKey(key);
        if code != NO_ERROR {
            return Err(anyhow!("写入登录自启失败（错误码 {code}）"));
        }
    }
    Ok(())
}

pub fn remove_user_autostart() {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = wide(SERVICE_NAME);
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let code = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut key,
        );
        if code == NO_ERROR {
            RegDeleteValueW(key, value_name.as_ptr());
            RegCloseKey(key);
        }
    }
}

// ------------------------------------------------------------------ 服务宿主
pub fn run_service(data_dir: &Path) -> Result<()> {
    let _ = DATA_DIR.set(data_dir.to_path_buf());
    let name = wide(SERVICE_NAME);
    let mut table: [SERVICE_TABLE_ENTRYW; 2] = unsafe { std::mem::zeroed() };
    table[0].lpServiceName = name.as_ptr() as *mut u16;
    table[0].lpServiceProc = Some(service_main);
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(1063) {
            return Err(anyhow!(
                "该命令必须由 Windows 服务管理器启动（请使用 install 注册服务）"
            ));
        }
        return Err(anyhow!("服务分发器启动失败：{err}"));
    }
    Ok(())
}

/// 服务启动失败时把原因同时写入 bootstrap.log 与 service-start-error.txt：
/// 服务没有控制台，日志未初始化前的失败若只走 eprintln 会彻底丢失。
fn record_service_error(data_dir: &Path, message: &str) {
    crate::logging::bootstrap(&data_dir.join("logs"), message);
    let _ = std::fs::write(
        data_dir.join("logs").join("service-start-error.txt"),
        message,
    );
}

unsafe extern "system" fn service_main(
    _argc: u32,
    _argv: *mut windows_sys::core::PWSTR,
) {
    let data_dir = DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(crate::util::portable_data_dir);
    let name = wide(SERVICE_NAME);
    let status_handle = RegisterServiceCtrlHandlerExW(
        name.as_ptr(),
        Some(control_handler),
        std::ptr::null(),
    );
    if status_handle.is_null() {
        record_service_error(&data_dir, "服务启动失败：注册服务控制处理程序失败");
        return;
    }
    let stop_event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if stop_event.is_null() {
        record_service_error(&data_dir, "服务启动失败：创建停机事件失败");
        set_status(status_handle, SERVICE_STOPPED, 0, 0, 0);
        return;
    }
    STOP_EVENT.store(stop_event as isize, Ordering::SeqCst);
    // 先清掉上一次的失败记录，避免本次启动失败时读到陈旧原因。
    let _ = std::fs::remove_file(data_dir.join("logs").join("service-start-error.txt"));
    set_status(status_handle, SERVICE_START_PENDING, 1, 30000, 0);

    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
    let stop_event_isize = stop_event as isize;
    let worker_data_dir = data_dir.clone();
    let worker = match std::thread::Builder::new()
        .name("lansync-service".into())
        .spawn(move || {
            let result = run_service_worker(worker_data_dir, stop_event_isize, ready_tx.clone());
            if let Err(err) = &result {
                logging::error("lansync.service", &format!("服务运行失败：{err:#}"));
            }
        }) {
        Ok(handle) => handle,
        Err(err) => {
            let message = format!("服务启动失败：无法创建工作线程：{err}");
            record_service_error(&data_dir, &message);
            set_status(status_handle, SERVICE_STOPPED, 99, 0, 0);
            return;
        }
    };

    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {
            set_status(
                status_handle,
                SERVICE_RUNNING,
                0,
                0,
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            );
            let _ = worker.join();
            set_status(status_handle, SERVICE_STOPPED, 0, 0, 0);
        }
        Ok(Err(err)) => {
            let message = format!("服务启动失败：{err}");
            record_service_error(&data_dir, &message);
            logging::error("lansync.service", &message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_status(status_handle, SERVICE_STOPPED, 99, 0, 0);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let message = "服务启动失败：服务工作线程在工作前意外退出";
            record_service_error(&data_dir, message);
            logging::error("lansync.service", message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_status(status_handle, SERVICE_STOPPED, 99, 0, 0);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let message = "服务启动失败：30 秒内未完成初始化";
            record_service_error(&data_dir, message);
            logging::error("lansync.service", message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_status(status_handle, SERVICE_STOPPED, 99, 0, 0);
        }
    }
}

/// HandlerEx 的参数顺序是 (dwControl, dwEventType, lpEventData, lpContext)：
/// 停止/关机请求在第一个参数里，第二个参数对 STOP 是 0。此前误看第二个参数，
/// 导致 `sc stop` / 更新脚本 `sc stop LanSync` 永远无法让服务优雅退出。
unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        let handle = STOP_EVENT.load(Ordering::SeqCst);
        if handle != 0 {
            SetEvent(handle as *mut c_void);
        }
    }
    0
}

fn set_status(
    handle: SERVICE_STATUS_HANDLE,
    state: u32,
    checkpoint: u32,
    wait_hint: u32,
    accepted: u32,
) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: if state == SERVICE_STOPPED && checkpoint == 99 {
            ERROR_SERVICE_SPECIFIC_ERROR
        } else {
            NO_ERROR
        },
        dwServiceSpecificExitCode: if checkpoint == 99 { 1 } else { 0 },
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint,
    };
    unsafe {
        SetServiceStatus(handle, &status);
    }
}

fn run_service_worker(
    data_dir: PathBuf,
    stop_event: isize,
    ready: mpsc::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let mut lock = InstanceLock::new(data_dir.join("lansync.lock"));
    if !lock.acquire(5.0) {
        let message = "同一数据目录已有 LanSync 实例在运行".to_string();
        let _ = ready.send(Err(message.clone()));
        return Err(anyhow!(message));
    }
    let setup = (|| -> Result<(std::sync::Arc<Orchestrator>, Option<std::sync::Arc<WebUI>>)> {
        let cfg = Config::load(&data_dir).map_err(|err| {
            crate::logging::bootstrap(&data_dir.join("logs"), &format!("服务模式加载配置失败：{err:#}"));
            err
        })?;
        logging::init(&cfg.log_dir(), false);
        let host = Orchestrator::new(cfg, "service", true, None, 5.0)?;
        host.start()?;
        let web = match WebUI::start(std::sync::Arc::clone(&host)) {
            Ok(web) => Some(web),
            Err(err) => {
                logging::error("lansync.web", &format!("服务模式界面启动失败：{err}"));
                None
            }
        };
        Ok((host, web))
    })();
    let (host, web) = match setup {
        Ok(value) => value,
        Err(err) => {
            let _ = ready.send(Err(err.to_string()));
            return Err(err);
        }
    };
    let _ = ready.send(Ok(()));
    let stop_handle = stop_event as *mut c_void;
    while !host.should_quit() {
        let wait = unsafe { WaitForSingleObject(stop_handle, 300) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
    }
    if let Some(web) = web {
        web.stop();
    }
    host.stop();
    lock.release();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
    };

    #[test]
    fn service_name_is_stable() {
        assert_eq!(SERVICE_NAME, "LanSync");
    }

    #[test]
    fn service_start_error_is_persisted_for_start_command() {
        let dir = crate::testutil::test_dir("service-error-log");
        record_service_error(&dir, "服务启动失败：测试原因");
        let bootstrap = std::fs::read_to_string(dir.join("logs").join("bootstrap.log")).unwrap();
        assert!(bootstrap.contains("测试原因"), "bootstrap.log 应记录早期失败原因");
        let detail =
            std::fs::read_to_string(dir.join("logs").join("service-start-error.txt")).unwrap();
        assert_eq!(detail, "服务启动失败：测试原因");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_stop_control_reads_first_handler_argument() {
        unsafe {
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            assert!(!event.is_null());
            STOP_EVENT.store(event as isize, Ordering::SeqCst);
            // SCM 下发 SERVICE_CONTROL_STOP 时 dwEventType 为 0，必须仍触发停机事件。
            control_handler(
                SERVICE_CONTROL_STOP,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_eq!(
                WaitForSingleObject(event, 0),
                WAIT_OBJECT_0,
                "停止控制必须置位停机事件（参数顺序 dwControl 在前）"
            );
            windows_sys::Win32::Foundation::CloseHandle(event);
            // 反向验证：只有第二个参数等于 STOP 而 dwControl 是其它值时不得误触发。
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            STOP_EVENT.store(event as isize, Ordering::SeqCst);
            control_handler(
                0x0004,
                SERVICE_CONTROL_STOP,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_ne!(
                WaitForSingleObject(event, 0),
                WAIT_OBJECT_0,
                "仅 event_type 匹配不应触发停止"
            );
            windows_sys::Win32::Foundation::CloseHandle(event);
            STOP_EVENT.store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn status_never_panics() {
        let _ = status();
    }

    #[test]
    fn quoted_arg_wraps_path_with_quotes() {
        let p = Path::new("D:/apps/lan-sync.exe");
        assert_eq!(quoted_arg(p), "\"D:/apps/lan-sync.exe\"");
    }

    #[test]
    fn service_bin_path_data_dir_is_parsed() {
        // 安装时写入的 binPath 形如： "D:\apps\lan-sync.exe" service --data-dir "D:\LanSyncData"
        let command = r#""D:\apps with space\lan-sync.exe" service --data-dir "D:\LanSync Data""#;
        assert_eq!(
            parse_data_dir_arg(command).as_deref(),
            Some(Path::new(r"D:\LanSync Data"))
        );
        let bare = r#"D:\apps\lan-sync.exe service --data-dir D:\LanSyncData"#;
        assert_eq!(
            parse_data_dir_arg(bare).as_deref(),
            Some(Path::new(r"D:\LanSyncData"))
        );
        // 不带 --data-dir 或只是前缀相同的参数不能误识别。
        assert_eq!(parse_data_dir_arg(r#""D:\apps\lan-sync.exe" service"#), None);
        assert_eq!(
            parse_data_dir_arg(r#"D:\apps\lan-sync.exe run --data-dirx D:\x"#),
            None
        );
    }

    #[test]
    fn bin_path_exe_dir_and_restore_targets_are_parsed() {
        let command =
            r#""C:\Program Files\LanSync\lan-sync.exe" service --data-dir "C:\ProgramData\LanSync""#;
        assert_eq!(
            parse_exe_dir_from_bin_path(command).as_deref(),
            Some(Path::new(r"C:\Program Files\LanSync"))
        );
        let bare = r#"C:\apps\lan-sync.exe service --data-dir C:\LanSyncData"#;
        assert_eq!(
            parse_exe_dir_from_bin_path(bare).as_deref(),
            Some(Path::new(r"C:\apps"))
        );
        assert_eq!(parse_exe_dir_from_bin_path(""), None);
        assert_eq!(parse_exe_dir_from_bin_path("lan-sync.exe"), None);

        // 服务 binPath 的安装目录与数据目录必须优先进入恢复列表；即使从其他
        // 副本目录执行卸载（current_exe 不同），真实安装目录也能被恢复。
        let targets = collect_restore_targets(
            Some(command),
            Some(Path::new(r"D:\other-copy\lan-sync.exe")),
            Path::new(r"C:\ProgramData\LanSync"),
        );
        let text: Vec<String> = targets
            .iter()
            .map(|p| p.to_string_lossy().to_lowercase())
            .collect();
        assert_eq!(text[0], r"c:\program files\lansync");
        assert_eq!(text[1], r"c:\programdata\lansync");
        assert!(text.contains(&r"d:\other-copy".to_string()));
        assert_eq!(
            text.iter().filter(|t| *t == r"c:\programdata\lansync").count(),
            1,
            "重复目录只保留一次"
        );
        // 服务配置不可读时回退当前 exe 目录与数据目录。
        let fallback = collect_restore_targets(
            None,
            Some(Path::new(r"D:\other-copy\lan-sync.exe")),
            Path::new(r"D:\other-copy\data"),
        );
        assert_eq!(fallback.len(), 2);
    }

    #[test]
    fn restore_install_acls_restores_and_consumes_backup_on_temp_dir() {
        let dir = crate::testutil::test_dir("acl-restore");
        std::fs::create_dir_all(&dir).unwrap();
        let before = read_dacl_sddl(&dir).expect("读取初始 DACL");
        backup_directory_acl(&dir);
        tighten_directory_acl(&dir).expect("收紧目录 ACL");
        let tightened = read_dacl_sddl(&dir).expect("读取收紧后 DACL");
        assert!(tightened.starts_with("D:PA"), "收紧后应为受保护 DACL：{tightened}");
        restore_install_acls(&[dir.clone()]);
        assert!(
            !dir.join("service-acl-backup.json").exists(),
            "恢复后应删除权限备份文件"
        );
        let restored = read_dacl_sddl(&dir).expect("读取恢复后 DACL");
        assert_ne!(restored, tightened, "恢复后不应停留在收紧的 ACL");
        // 恢复出来的应与初始 DACL 等价（owner 不落盘，比较 DACL 文本）。
        assert_eq!(restored, before, "恢复后 DACL 应与安装前一致");
        apply_dacl_sddl(&dir, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)")
            .expect("恢复测试目录权限");
        std::fs::remove_dir_all(&dir).expect("清理测试目录");
    }

    #[test]
    fn service_dir_sddl_is_valid_and_locked_down() {
        assert!(SERVICE_DIR_SDDL.starts_with("D:P("), "必须是受保护（禁用继承）的 DACL");
        assert!(SERVICE_DIR_SDDL.contains(";;;SY)"));
        assert!(SERVICE_DIR_SDDL.contains(";;;BA)"));
        assert!(!SERVICE_DIR_SDDL.contains(";;;WD)"), "不能给 Everyone 写权限");
        let sddl = wide(SERVICE_DIR_SDDL);
        unsafe {
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            );
            assert_ne!(ok, 0, "SDDL 模板必须能被系统解析");
            if !descriptor.is_null() {
                LocalFree(descriptor);
            }
        }
    }

    fn read_dacl_sddl(path: &Path) -> std::result::Result<String, String> {
        let path_w = wide(&path.to_string_lossy());
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let err = unsafe {
            GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if err != 0 {
            return Err(format!("GetNamedSecurityInfoW 错误码 {err}"));
        }
        let mut text_ptr: windows_sys::core::PWSTR = std::ptr::null_mut();
        let mut text_len = 0u32;
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text_ptr,
                &mut text_len,
            )
        };
        let result: std::result::Result<String, String> = if ok != 0 && !text_ptr.is_null() {
            let mut units = 0usize;
            unsafe {
                while *text_ptr.add(units) != 0 {
                    units += 1;
                }
                Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                    text_ptr, units,
                )))
            }
        } else {
            Err(format!(
                "ConvertSecurityDescriptorToString 失败 {}",
                unsafe { GetLastError() }
            ))
        };
        if !text_ptr.is_null() {
            unsafe { LocalFree(text_ptr as *mut c_void) };
        }
        if !descriptor.is_null() {
            unsafe { LocalFree(descriptor) };
        }
        result
    }

    fn apply_dacl_sddl(path: &Path, sddl_text: &str) -> std::result::Result<(), String> {
        let sddl = wide(sddl_text);
        let path_w = wide(&path.to_string_lossy());
        unsafe {
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(format!("解析 SDDL 失败 {}", GetLastError()));
            }
            let mut present = 0i32;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut defaulted = 0i32;
            let ok = GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted);
            if ok == 0 || present == 0 || dacl.is_null() {
                LocalFree(descriptor);
                return Err(format!("读取 DACL 失败 {}", GetLastError()));
            }
            let result = SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            );
            LocalFree(descriptor);
            if result != 0 {
                return Err(format!("SetNamedSecurityInfoW 错误码 {result}"));
            }
        }
        Ok(())
    }

    #[test]
    fn tighten_directory_acl_applies_protected_dacl_and_restores_on_temp_dir() {
        let dir = crate::testutil::test_dir("acl-apply");
        std::fs::create_dir_all(&dir).unwrap();
        let before = read_dacl_sddl(&dir).expect("读取收紧前 DACL");
        assert!(
            !before.starts_with("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)"),
            "测试目录初始不应已是目标 ACL"
        );
        tighten_directory_acl(&dir).expect("应用目录 ACL 收紧");
        let after = read_dacl_sddl(&dir).expect("读取收紧后 DACL");
        assert!(
            after.starts_with("D:PA"),
            "必须是受保护（禁用继承）的 DACL，实际：{after}"
        );
        assert!(after.contains(";;;SY)"), "缺少 SYSTEM：{after}");
        assert!(after.contains(";;;BA)"), "缺少 Administrators：{after}");
        assert!(after.contains(";;;BU)"), "缺少普通用户只读执行：{after}");
        assert!(!after.contains(";;;WD)"), "不能保留 Everyone 权限：{after}");
        assert_eq!(
            after.matches("(A;").count(),
            3,
            "收紧后的 DACL 只应包含 3 条显式 ACE（无继承追加），实际：{after}"
        );
        // 恢复成测试用户可删除的权限，再清理测试目录。
        apply_dacl_sddl(
            &dir,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)",
        )
        .expect("恢复测试目录权限");
        std::fs::remove_dir_all(&dir).expect("清理测试目录");
    }
}
