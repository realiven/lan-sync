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
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG,
    SERVICE_NO_CHANGE,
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

/// 程序目录收紧 ACL：SYSTEM / Administrators 完全控制，普通用户只读执行，
/// 禁用继承（防止普通用户替换 exe/DLL 提权）。程序目录不含私钥/口令。
pub const SERVICE_PROGRAM_DIR_SDDL: &str =
    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
/// 数据目录收紧 ACL：只给 SYSTEM / Administrators 完全控制，**绝不给普通用户读权限**。
/// `config.json` 明文保存设备私钥、群组口令和 `ui_token`；若普通用户可读，
/// 同机非管理员即可读取私钥冒充设备，或拿 `ui_token` 调 LocalSystem 的本地接口提权。
pub const SERVICE_DATA_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// 兼容旧引用的程序目录模板；数据目录必须使用 `SERVICE_DATA_DIR_SDDL`。
pub const SERVICE_DIR_SDDL: &str = SERVICE_PROGRAM_DIR_SDDL;

const ACL_MAX_DEPTH: u32 = 8;
const ACL_BACKUP_FILE: &str = "service-acl-backup.json";
const ACL_BACKUP_TMP: &str = "service-acl-backup.json.tmp";

/// 按程序目录模板收紧 ACL（程序文件使用）；数据目录必须走
/// `prepare_and_tighten_tree(..., SERVICE_DATA_DIR_SDDL, ...)`。
pub fn tighten_directory_acl(path: &Path) -> Result<()> {
    tighten_tree_items(&collect_tree_items(path, None), SERVICE_PROGRAM_DIR_SDDL)
}

fn tighten_tree_items(items: &[PathBuf], sddl_text: &str) -> Result<()> {
    for path in items {
        tighten_one_acl(path, sddl_text)?;
    }
    Ok(())
}

fn tighten_one_acl(path: &Path, sddl_text: &str) -> Result<()> {
    let sddl = wide(sddl_text);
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
/// 收集「根目录自身 + 将被收紧的所有子项」，备份和收紧共用同一列表与同一排除规则，
/// 保证被改过的每一个子文件/子目录都在备份清单里（跳过符号链接、备份文件、排除子树）。
fn collect_tree_items(root: &Path, exclude: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    collect_tree_children(root, 0, exclude, &mut out);
    out
}

fn collect_tree_children(dir: &Path, depth: u32, exclude: Option<&Path>, out: &mut Vec<PathBuf>) {
    if depth >= ACL_MAX_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        if name == ACL_BACKUP_FILE || name == ACL_BACKUP_TMP {
            continue;
        }
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if let Some(ex) = exclude {
            let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if canon == ex || canon.starts_with(ex) {
                continue;
            }
        }
        let is_dir = meta.is_dir();
        out.push(p.clone());
        if is_dir {
            collect_tree_children(&p, depth + 1, exclude, out);
        }
    }
}

/// 判断目录是否本身就是过宽的系统根目录（Windows / Program Files / ProgramData 根本身）。
/// 注意：只匹配根目录本身，**不包含其子目录**（如 `C:\Program Files\LanSync` 与它的 `data`
/// 必须照常收紧，否则数据目录会继承 Program Files 的“普通用户可读”权限泄露私钥）。
fn is_broad_or_system_dir(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for key in ["WINDIR", "ProgramFiles", "ProgramFiles(x86)", "SystemRoot", "ProgramData"] {
        if let Ok(value) = std::env::var(key) {
            if value.trim().is_empty() {
                continue;
            }
            let root = PathBuf::from(value);
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            if norm == root {
                return true;
            }
        }
    }
    false
}

/// 纯路径布局校验（不触碰 SCM）：防止数据目录与程序目录重叠导致递归 ACL 互相覆盖，
/// 以及防止对 `ProgramData` 等系统根目录本身施加仅 SYSTEM/Admins 的私有权限。
fn validate_service_data_dir_layout(
    data_dir_canon: &Path,
    exe_canon: &Path,
    broad_system_root: bool,
) -> Result<()> {
    if exe_canon.starts_with(data_dir_canon) {
        return Err(anyhow!(
            "数据目录不能与程序目录相同或作为程序文件的上级目录（{}）；请使用独立子目录（默认 程序目录\\data）",
            data_dir_canon.display()
        ));
    }
    if broad_system_root || data_dir_canon.parent().is_none() {
        return Err(anyhow!(
            "数据目录不能是系统根目录本身（{}），请指定 LanSync 专属子目录（如 C:\\ProgramData\\LanSync）",
            data_dir_canon.display()
        ));
    }
    Ok(())
}

pub fn install(data_dir: &Path) -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("注册 Windows 服务需要管理员权限，请右键以管理员身份运行"));
    }
    // 服务安装会收紧目录权限。普通用户目录（便携版常见布局）不接受这种不可逆改动：
    // 要么用户改到受保护目录，要么改用 install --user 登录自启。
    if crate::util::is_user_writable_path(data_dir) {
        return Err(anyhow!(
            "服务安装会收紧目录权限，数据目录不能放在当前用户可写目录（{}）。\n\
             请把数据目录放到受保护目录（如 C:\\ProgramData\\LanSync），或改用 install --user 登录自启。",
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
    let data_dir_canon = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let exe_canon = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    validate_service_data_dir_layout(
        &data_dir_canon,
        &exe_canon,
        is_broad_or_system_dir(&data_dir_canon),
    )?;
    // 数据目录只给 SYSTEM/Administrators（防普通用户读取私钥/口令/ui_token）；
    // 程序目录给 SYSTEM/Administrators 完全控制 + 普通用户只读执行，并排除嵌套的数据目录子树，
    // 避免程序目录递归把 data\ 重新改回普通用户可读。
    let mut snapshots: Vec<PathBuf> = Vec::new();
    prepare_and_tighten_tree(&data_dir_canon, SERVICE_DATA_DIR_SDDL, None)?;
    snapshots.push(data_dir_canon.clone());
    if let Some(dir) = exe_canon.parent() {
        if is_broad_or_system_dir(dir) {
            logging::warn(
                "lansync.service",
                &format!("程序目录位于系统根目录，程序目录沿用原 ACL（数据目录已单独收紧）: {}", dir.display()),
            );
        } else {
            let exclude = if data_dir_canon.starts_with(dir) {
                Some(data_dir_canon.as_path())
            } else {
                None
            };
            if let Err(err) = prepare_and_tighten_tree(dir, SERVICE_PROGRAM_DIR_SDDL, exclude) {
                return Err(rollback_acl_error(err, &snapshots));
            }
            snapshots.push(dir.to_path_buf());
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
    let mut service_existed = false;
    unsafe {
        let scm = OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
        );
        if scm.is_null() {
            return Err(rollback_acl_error(
                anyhow!("打开服务管理器失败（需要管理员权限）"),
                &snapshots,
            ));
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
                return Err(rollback_acl_error(
                    anyhow!("创建服务失败（错误码 {code}）"),
                    &snapshots,
                ));
            }
            service_existed = true;
            service = OpenServiceW(scm, name.as_ptr(), SERVICE_ALL_ACCESS);
            if service.is_null() {
                let code = GetLastError();
                CloseServiceHandle(scm);
                return Err(rollback_acl_error(
                    anyhow!("打开已存在服务失败（错误码 {code}）"),
                    &snapshots,
                ));
            }
            // 重装已存在且正在运行的服务：必须先停止旧实例，否则改完 binPath 后 start_service
            // 遇到“服务已在运行”直接报成功，实际仍在跑旧进程与旧数据目录。
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(service, &mut status) != 0
                && status.dwCurrentState != SERVICE_STOPPED
            {
                ControlService(service, SERVICE_CONTROL_STOP, &mut status);
                let deadline = std::time::Instant::now() + Duration::from_secs(15);
                while std::time::Instant::now() < deadline {
                    if QueryServiceStatus(service, &mut status) != 0
                        && status.dwCurrentState == SERVICE_STOPPED
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                if status.dwCurrentState != SERVICE_STOPPED {
                    CloseServiceHandle(service);
                    CloseServiceHandle(scm);
                    return Err(rollback_acl_error(
                        anyhow!("已存在的服务停止超时，已取消重装（请先手动停止 LanSync 服务后重试）"),
                        &snapshots,
                    ));
                }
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
                return Err(rollback_acl_error(
                    anyhow!("更新服务配置失败（错误码 {code}）"),
                    &snapshots,
                ));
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
        if ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            &mut failure as *mut _ as *const c_void,
        ) == 0
        {
            let code = GetLastError();
            logging::warn(
                "lansync.service",
                &format!("配置服务失败恢复动作失败（错误码 {code}）"),
            );
        }
        // 必须打开此标志：服务线程 panic/异常退出时 SCM 报的是非 0 的“非崩溃失败”，
        // 不开这个标志上面配置的 5/30/60 秒重启动作不会执行。
        let mut failure_flag = SERVICE_FAILURE_ACTIONS_FLAG {
            fFailureActionsOnNonCrashFailures: 1,
        };
        if ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            &mut failure_flag as *mut _ as *const c_void,
        ) == 0
        {
            let code = GetLastError();
            logging::warn(
                "lansync.service",
                &format!("开启非崩溃失败重启标志失败（错误码 {code}）"),
            );
        }
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    // 服务注册后立即尝试启动；start_service 成功时已保证状态为 SERVICE_RUNNING，
    // 失败时它自己返回 Err（含中文状态码说明），这里不能再拿中文状态串去比对
    // "RUNNING"——那必然对不上，会把“安装成功且正在运行”误报成“启动失败”。
    if let Err(err) = start_service() {
        // 全新注册失败：删除刚创建的服务并恢复原目录权限；
        // 若服务在本次安装前就已存在，绝不把用户原有服务整条删掉。
        let base_err = rollback_acl_error(err, &snapshots);
        if service_existed {
            return Err(anyhow!(
                "{base_err:#}（原服务仍保留注册，可修正配置后手动启动 LanSync 服务）"
            ));
        }
        return Err(match uninstall_quiet().err() {
            Some(cerr) => anyhow!("{base_err:#}；同时清理未启动成功的新服务条目失败：{cerr:#}"),
            None => base_err,
        });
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
            if status.dwCurrentState != SERVICE_STOPPED {
                CloseServiceHandle(service);
                CloseServiceHandle(scm);
                return Err(anyhow!("服务停止超时，未能删除服务"));
            }
        }
        if DeleteService(service) == 0 {
            let code = GetLastError();
            CloseServiceHandle(service);
            CloseServiceHandle(scm);
            if code != 1072 {
                // 1072 = ERROR_SERVICE_MARKED_FOR_DELETE（已被标记删除，无需视为失败）
                return Err(anyhow!("删除服务失败（错误码 {code}）"));
            }
        }
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("卸载 Windows 服务需要管理员权限"));
    }
    // 卸载后恢复安装前的目录权限（含所有被递归收紧的子文件/子目录），
    // 避免卸载后用户仍无法写入自己的文件。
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
                restore_install_acls(&restore_targets)?;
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
    restore_install_acls(&restore_targets)?;
    Ok(())
}

fn rollback_acl_error(orig: anyhow::Error, targets: &[PathBuf]) -> anyhow::Error {
    match restore_install_acls(targets) {
        Ok(()) => orig,
        Err(rerr) => anyhow!("{orig:#}；同时自动恢复目录权限未完全成功：{rerr:#}"),
    }
}

/// SDDL 的 `D:` 与第一个 `(` 之间是 DACL 控制位标志，含 `P` 表示禁用继承（protected）。
fn sddl_dacl_is_protected(sddl_text: &str) -> bool {
    sddl_text
        .strip_prefix("D:")
        .unwrap_or("")
        .split('(')
        .next()
        .unwrap_or("")
        .contains('P')
}

fn relative_slash_path(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| anyhow!("子项不在权限根目录内：{}", path.display()))?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => return Err(anyhow!("子项路径包含非普通组件：{}", path.display())),
        }
    }
    Ok(parts.join("/"))
}

/// 只接受普通文件/目录名组成的相对路径，拒绝 `..`、绝对路径、盘符与反斜杠拼接绕过。
fn safe_relative_path(rel: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    if rel.is_empty() {
        return Ok(out);
    }
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains('\\')
            || part.contains(':')
        {
            return Err(anyhow!("权限备份含非法相对路径：{rel}"));
        }
        out.push(part);
    }
    Ok(out)
}

/// 先完整备份根目录及全部待收紧子项的 DACL 并落盘校验，再收紧权限。
/// 备份失败时绝不改任何 ACL；收紧中途失败时立即用刚写入的备份回滚。
fn prepare_and_tighten_tree(root: &Path, sddl_text: &str, exclude: Option<&Path>) -> Result<()> {
    use std::io::Write;
    let backup = root.join(ACL_BACKUP_FILE);
    if backup.exists() {
        // 上次安装异常中断留下的旧备份记录的是更早的原始权限：先按它还原，绝不拿
        // 已经收紧过的 ACL 覆盖原始备份（否则永远还原不到最初状态）。
        restore_one_tree(root)?;
    }
    let items = collect_tree_items(root, exclude);
    let mut entries = Vec::with_capacity(items.len());
    for p in &items {
        let sddl = read_directory_dacl(p)?;
        let protected = sddl_dacl_is_protected(&sddl);
        let rel = relative_slash_path(root, p)?;
        entries.push(serde_json::json!({
            "rel": rel,
            "sddl": sddl,
            "protected": protected,
        }));
    }
    let doc = serde_json::json!({
        "version": 2,
        "created_at": crate::util::now_secs(),
        "entries": entries,
    })
    .to_string();
    let tmp = root.join(ACL_BACKUP_TMP);
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|err| anyhow!("创建权限备份临时文件失败（{}）：{err}", tmp.display()))?;
        file.write_all(doc.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &backup)
            .map_err(|err| anyhow!("写入权限备份失败（{}）：{err}", backup.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("未修改任何权限，因权限备份失败而中止安装：{err:#}"));
    }
    let verified = std::fs::read_to_string(&backup)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("entries").and_then(|e| e.as_array()).map(|a| a.len()));
    if verified != Some(items.len()) {
        let _ = std::fs::remove_file(&backup);
        return Err(anyhow!("权限备份校验不一致，未修改任何权限而中止安装"));
    }
    if let Err(err) = tighten_tree_items(&items, sddl_text) {
        let roots = [root.to_path_buf()];
        return Err(rollback_acl_error(err, &roots));
    }
    Ok(())
}

fn apply_one_dacl(path: &Path, sddl_text: &str, protected: bool) -> Result<()> {
    let path_w = wide_path(path);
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
            return Err(anyhow!("解析权限备份 SDDL 失败（错误码 {}）", GetLastError()));
        }
        let mut present = 0i32;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut defaulted = 0i32;
        let ok = GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted);
        if ok == 0 || (present != 0 && dacl.is_null()) {
            let code = GetLastError();
            LocalFree(descriptor);
            return Err(anyhow!("读取权限备份 DACL 失败（错误码 {code}）"));
        }
        let flags = DACL_SECURITY_INFORMATION
            | if protected {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                UNPROTECTED_DACL_SECURITY_INFORMATION
            };
        let result = SetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        );
        LocalFree(descriptor);
        if result != 0 {
            return Err(anyhow!("恢复权限失败（错误码 {result}）：{}", path.display()));
        }
    }
    Ok(())
}

/// 还原单个目录树：子项先于根目录恢复，保留原 protected/inherit 标志；
/// 全部成功才删除备份文件，任何一项失败都保留备份并返回错误。
fn restore_one_tree(root: &Path) -> Result<()> {
    let backup = root.join(ACL_BACKUP_FILE);
    if !backup.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&backup)
        .map_err(|err| anyhow!("读取权限备份失败（{}）：{err}", backup.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|err| anyhow!("权限备份损坏（{}）：{err}，已保留备份文件", backup.display()))?;
    let mut items: Vec<(PathBuf, String, bool)> = Vec::new();
    if let Some(arr) = value.get("entries").and_then(|e| e.as_array()) {
        if arr.is_empty() {
            return Err(anyhow!("权限备份 entries 为空（{}），已保留备份文件", backup.display()));
        }
        for item in arr {
            let rel = item
                .get("rel")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("权限备份缺少 rel 字段，已保留备份文件"))?;
            let sddl = item
                .get("sddl")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("权限备份缺少 sddl 字段，已保留备份文件"))?
                .to_string();
            let protected = item
                .get("protected")
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| sddl_dacl_is_protected(&sddl));
            let target = if rel.is_empty() {
                root.to_path_buf()
            } else {
                root.join(safe_relative_path(rel)?)
            };
            items.push((target, sddl, protected));
        }
    } else if let Some(dacl) = value.get("dacl").and_then(|v| v.as_str()) {
        // 兼容 v1.0.12 写的 version=1 单根目录备份。
        let protected = sddl_dacl_is_protected(dacl);
        items.push((root.to_path_buf(), dacl.to_string(), protected));
    } else {
        return Err(anyhow!("权限备份格式无法识别（{}），已保留备份文件", backup.display()));
    }

    // 深路径（子文件/子目录）先恢复，根目录最后恢复，避免根目录设置影响后续项。
    items.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.components().count()));
    let mut errors = Vec::new();
    for (p, sddl, protected) in &items {
        // 备份之后被正常生命周期删除的文件（轮转掉的旧日志、已清理的更新包/临时文件）
        // 没有权限需要恢复：跳过即可，不能让卸载/重装永远卡在这些已消失的路径上。
        match std::fs::symlink_metadata(p) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                errors.push(format!("检查待恢复路径失败（{}）：{err}", p.display()));
                continue;
            }
            Ok(_) => {}
        }
        if let Err(err) = apply_one_dacl(p, sddl, *protected) {
            errors.push(format!("{err:#}"));
        }
    }
    if !errors.is_empty() {
        return Err(anyhow!(
            "{} 项权限恢复失败（备份已保留在 {}，可修复原因后重试）：{}",
            errors.len(),
            backup.display(),
            errors.iter().take(4).cloned().collect::<Vec<_>>().join("；")
        ));
    }
    std::fs::remove_file(&backup)
        .map_err(|err| anyhow!("权限已恢复，但删除备份 {} 失败：{err}", backup.display()))?;
    Ok(())
}

/// 恢复安装前记录的目录权限（根目录与全部已备份子项；owner 不落盘）。
/// 没有备份文件的候选目录视为未改过 ACL 直接跳过；有备份但恢复失败则汇总报错。
fn restore_install_acls(targets: &[PathBuf]) -> Result<()> {
    let mut errors = Vec::new();
    for dir in targets {
        if let Err(err) = restore_one_tree(dir) {
            errors.push(format!("{err:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "共 {} 个目录权限未完全恢复：{}",
            errors.len(),
            errors.join(" | ")
        ))
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// 读取文件或目录 DACL 的 SDDL 文本（仅 DACL，不含 owner）。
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
            return Err(anyhow!("读取路径 DACL 失败（错误码 {err}）"));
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
            return Err(anyhow!("路径 DACL 为空"));
        }
        Ok(text)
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
        set_stopped_status(status_handle, false);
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
            match run_service_worker(worker_data_dir, stop_event_isize, ready_tx.clone()) {
                Ok(()) => true,
                Err(err) => {
                    logging::error("lansync.service", &format!("服务运行失败：{err:#}"));
                    false
                }
            }
        }) {
        Ok(handle) => handle,
        Err(err) => {
            let message = format!("服务启动失败：无法创建工作线程：{err}");
            record_service_error(&data_dir, &message);
            set_stopped_status(status_handle, false);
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
            // worker 返回 Err 或 panic（join 为 Err）都必须按失败退出（非零退出码），
            // 不能向 SCM 谎报“正常退出(0)”导致失败恢复策略不触发、用户也看不到故障。
            let ok = worker_join_ok(worker.join());
            if !ok {
                record_service_error(
                    &data_dir,
                    "服务运行异常结束（非用户请求的正常停止），将由服务失败恢复策略处理",
                );
            }
            set_stopped_status(status_handle, ok);
        }
        Ok(Err(err)) => {
            let message = format!("服务启动失败：{err}");
            record_service_error(&data_dir, &message);
            logging::error("lansync.service", &message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_stopped_status(status_handle, false);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let message = "服务启动失败：服务工作线程在工作前意外退出";
            record_service_error(&data_dir, message);
            logging::error("lansync.service", message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_stopped_status(status_handle, false);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let message = "服务启动失败：30 秒内未完成初始化";
            record_service_error(&data_dir, message);
            logging::error("lansync.service", message);
            unsafe {
                SetEvent(stop_event);
            }
            let _ = worker.join();
            set_stopped_status(status_handle, false);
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

fn worker_join_ok(result: std::thread::Result<bool>) -> bool {
    result.unwrap_or(false)
}

fn stopped_status_codes(ok: bool) -> (u32, u32) {
    if ok {
        (NO_ERROR, 0)
    } else {
        (ERROR_SERVICE_SPECIFIC_ERROR, 1)
    }
}

fn set_stopped_status(handle: SERVICE_STATUS_HANDLE, ok: bool) {
    let (win32_code, specific_code) = stopped_status_codes(ok);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_STOPPED,
        dwControlsAccepted: 0,
        dwWin32ExitCode: win32_code,
        dwServiceSpecificExitCode: specific_code,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    unsafe {
        SetServiceStatus(handle, &status);
    }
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
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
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
        let last_update = crate::cli::report_last_update_result(&cfg);
        let host = Orchestrator::new(cfg, "service", true, None, 5.0)?;
        if let Some((ok, phase, detail)) = &last_update {
            host.restore_last_update_result(phase, detail, *ok);
        }
        host.start()?;
        crate::memguard::start(std::sync::Arc::clone(&host));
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
        prepare_and_tighten_tree(&dir, SERVICE_DATA_DIR_SDDL, None).expect("备份并收紧目录 ACL");
        let tightened = read_dacl_sddl(&dir).expect("读取收紧后 DACL");
        assert!(tightened.starts_with("D:PA"), "收紧后应为受保护 DACL：{tightened}");
        assert!(!tightened.contains(";;;BU)"), "数据目录收紧后普通用户不可读：{tightened}");
        restore_install_acls(&[dir.clone()]).expect("恢复目录权限");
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
        assert_eq!(SERVICE_DIR_SDDL, SERVICE_PROGRAM_DIR_SDDL);
        for template in [SERVICE_PROGRAM_DIR_SDDL, SERVICE_DATA_DIR_SDDL] {
            assert!(template.starts_with("D:P("), "必须是受保护（禁用继承）的 DACL");
            assert!(template.contains(";;;SY)"));
            assert!(template.contains(";;;BA)"));
            assert!(!template.contains(";;;WD)"), "不能给 Everyone 权限");
            let sddl = wide(template);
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
        assert!(SERVICE_PROGRAM_DIR_SDDL.contains(";;;BU)"), "程序目录允许普通用户只读执行");
        assert!(
            !SERVICE_DATA_DIR_SDDL.contains(";;;BU)"),
            "数据目录严禁给普通用户（含只读）权限，防止私钥/ui_token 泄露"
        );
        assert!(!sddl_dacl_is_protected("D:AI(A;OICI;FA;;;SY)"));
        assert!(sddl_dacl_is_protected("D:PAI(A;OICI;FA;;;SY)"));
        assert!(sddl_dacl_is_protected("D:P(A;OICI;FA;;;SY)"));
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

    #[test]
    fn data_tree_nested_in_program_tree_stays_private_and_restores_children() {
        let root = crate::testutil::test_dir("acl-nested-program-data");
        let prog = root.join("prog");
        let data = prog.join("data");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::create_dir_all(data.join("logs")).unwrap();
        std::fs::write(prog.join("lan-sync.exe.dummy"), b"exe").unwrap();
        std::fs::write(data.join("config.json"), b"private-key-material").unwrap();
        std::fs::write(data.join("sub").join("inner.txt"), b"inner").unwrap();
        // 预置一个本来就是 protected DACL 的子目录，测试 protected 标志也按原样恢复。
        let protected_sub_sddl = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)";
        apply_dacl_sddl(&data.join("sub"), protected_sub_sddl).unwrap();

        let prog_canon = std::fs::canonicalize(&prog).unwrap();
        let data_canon = std::fs::canonicalize(&data).unwrap();
        let before_config = read_dacl_sddl(&data.join("config.json")).unwrap();
        let before_sub = read_dacl_sddl(&data.join("sub")).unwrap();
        let before_inner = read_dacl_sddl(&data.join("sub").join("inner.txt")).unwrap();
        let before_prog_file = read_dacl_sddl(&prog.join("lan-sync.exe.dummy")).unwrap();

        // 与 install() 完全相同的顺序与排除参数：先收紧 data，再收紧 prog 并排除 data。
        prepare_and_tighten_tree(&data_canon, SERVICE_DATA_DIR_SDDL, None).unwrap();
        prepare_and_tighten_tree(
            &prog_canon,
            SERVICE_PROGRAM_DIR_SDDL,
            Some(data_canon.as_path()),
        )
        .unwrap();

        for private_path in [
            data_canon.clone(),
            data_canon.join("config.json"),
            data_canon.join("sub"),
            data_canon.join("sub").join("inner.txt"),
            data_canon.join("logs"),
        ] {
            let sddl = read_dacl_sddl(&private_path).unwrap();
            assert!(!sddl.contains(";;;BU)"), "数据子项出现普通用户读权限：{private_path:?} -> {sddl}");
            assert!(!sddl.contains(";;;WD)"), "数据子项出现 Everyone 权限：{private_path:?}");
            assert!(sddl.contains(";;;SY)") && sddl.contains(";;;BA)"));
        }
        let prog_file_sddl = read_dacl_sddl(&prog_canon.join("lan-sync.exe.dummy")).unwrap();
        assert!(prog_file_sddl.contains(";;;BU)"), "程序文件仍允许普通用户读取执行");
        assert!(data_canon.join("service-acl-backup.json").exists());
        assert!(prog_canon.join("service-acl-backup.json").exists());

        // 卸载恢复（先程序目录后数据目录，与 collect_restore_targets 顺序一致）。
        restore_install_acls(&[prog_canon.clone(), data_canon.clone()]).expect("递归恢复权限");
        assert!(!data_canon.join("service-acl-backup.json").exists());
        assert!(!prog_canon.join("service-acl-backup.json").exists());
        assert_eq!(
            read_dacl_sddl(&data_canon.join("config.json")).unwrap(),
            before_config,
            "config.json 子项 DACL 必须还原"
        );
        assert_eq!(
            read_dacl_sddl(&data.join("sub")).unwrap(),
            before_sub,
            "原本 protected 的子目录连 protected 标志一起还原"
        );
        assert_eq!(
            read_dacl_sddl(&data.join("sub").join("inner.txt")).unwrap(),
            before_inner,
            "继承型子文件恢复后不应残留 D:P 禁继承标志"
        );
        assert_eq!(
            read_dacl_sddl(&prog.join("lan-sync.exe.dummy")).unwrap(),
            before_prog_file
        );
        // 功能级验证：当前普通属主确实能重新写入/删除子目录里的文件（不再被永久锁死）。
        let probe = data.join("sub").join("write-after-restore.txt");
        std::fs::write(&probe, b"ok").expect("恢复后可写入子目录");
        std::fs::remove_file(&probe).expect("恢复后可删除子目录文件");
        std::fs::remove_dir_all(&root).expect("清理测试目录");
    }

    #[test]
    fn repeated_tighten_never_overwrites_original_backup_with_tightened_acl() {
        let dir = crate::testutil::test_dir("acl-double-prepare");
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("secret.txt");
        std::fs::write(&child, b"x").unwrap();
        let before_child = read_dacl_sddl(&child).unwrap();
        prepare_and_tighten_tree(&dir, SERVICE_DATA_DIR_SDDL, None).unwrap();
        // 模拟上次未卸载又跑一次安装：不能把已经收紧的 ACL 当成“原始权限”写进备份。
        prepare_and_tighten_tree(&dir, SERVICE_DATA_DIR_SDDL, None).unwrap();
        restore_install_acls(&[dir.clone()]).unwrap();
        assert_eq!(read_dacl_sddl(&child).unwrap(), before_child);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_failure_or_unsafe_path_keeps_backup_and_reports_error() {
        let dir = crate::testutil::test_dir("acl-restore-fail");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let canon = std::fs::canonicalize(&dir).unwrap();
        prepare_and_tighten_tree(&canon, SERVICE_DATA_DIR_SDDL, None).unwrap();
        let backup = canon.join(ACL_BACKUP_FILE);
        let good_text = std::fs::read_to_string(&backup).unwrap();
        let good_json: serde_json::Value = serde_json::from_str(&good_text).unwrap();

        // 场景 1：真实恢复失败（损坏的 SDDL）必须报错并保留备份；已不存在的文件另由专门用例验证跳过。
        let mut bad_sddl = good_json.clone();
        let arr = bad_sddl["entries"].as_array_mut().unwrap();
        let child_entry = arr.iter_mut().find(|e| e["rel"] == "a.txt").unwrap();
        child_entry["sddl"] = serde_json::json!("NOT_A_VALID_SDDL");
        std::fs::write(&backup, serde_json::to_string(&bad_sddl).unwrap()).unwrap();
        let err = restore_install_acls(&[canon.clone()]).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(backup.exists(), "部分恢复失败时必须保留备份文件，不能假装成功");

        // 场景 2：路径穿越条目 `../x` 直接拒绝且保留备份。
        let mut traversal = good_json.clone();
        let arr2 = traversal["entries"].as_array_mut().unwrap();
        let child_entry2 = arr2.iter_mut().find(|e| e["rel"] == "a.txt").unwrap();
        child_entry2["rel"] = serde_json::json!("../outside.txt");
        std::fs::write(&backup, serde_json::to_string(&traversal).unwrap()).unwrap();
        assert!(restore_install_acls(&[canon.clone()]).is_err());
        assert!(backup.exists(), "非法路径报错时同样保留备份");

        // 场景 3：备份损坏（非 JSON）也不静默删文件。
        std::fs::write(&backup, "{not json").unwrap();
        assert!(restore_install_acls(&[canon.clone()]).is_err());
        assert!(backup.exists(), "损坏备份不得被静默删除");

        // 恢复正确备份后可正常还原并消费备份。
        std::fs::write(&backup, &good_text).unwrap();
        restore_install_acls(&[canon.clone()]).unwrap();
        assert!(!backup.exists());
        std::fs::remove_dir_all(&dir).expect("清理测试目录");
    }

    #[test]
    fn restore_acl_skips_items_deleted_since_backup_and_consumes_backup() {
        let dir = crate::testutil::test_dir("acl-restore-missing-ok");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), b"keep").unwrap();
        std::fs::write(dir.join("old-rotated.log"), b"old").unwrap();
        let canon = std::fs::canonicalize(&dir).unwrap();
        prepare_and_tighten_tree(&canon, SERVICE_DATA_DIR_SDDL, None).unwrap();
        let backup = canon.join(ACL_BACKUP_FILE);
        assert!(backup.exists());
        // 模拟服务运行期间日志轮转删掉了 old-rotated.log。
        std::fs::remove_file(canon.join("old-rotated.log")).unwrap();
        restore_install_acls(&[canon.clone()])
            .expect("备份后已被删除的文件应跳过，不能卡死卸载/重装");
        assert!(!backup.exists(), "现存项恢复完成后备份应正常消费");
        assert!(canon.join("keep.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layout_guard_and_broad_root_rules_block_dangerous_service_dirs() {
        let exe = Path::new(r"C:\Program Files\LanSync\lan-sync.exe");
        let normal_data = Path::new(r"C:\Program Files\LanSync\data");
        assert!(validate_service_data_dir_layout(normal_data, exe, false).is_ok());
        assert!(
            validate_service_data_dir_layout(
                Path::new(r"C:\Program Files\LanSync"),
                exe,
                false
            )
            .is_err(),
            "数据目录等于程序目录必须拒绝"
        );
        assert!(
            validate_service_data_dir_layout(
                Path::new(r"C:\Program Files"),
                exe,
                true
            )
            .is_err(),
            "数据目录是程序目录上级必须拒绝"
        );
        assert!(validate_service_data_dir_layout(
            Path::new(r"C:\ProgramData"),
            Path::new(r"D:\app\lan-sync.exe"),
            true
        )
        .is_err());

        if let Ok(pf) = std::env::var("ProgramFiles") {
            let root = PathBuf::from(&pf);
            assert!(is_broad_or_system_dir(&root), "Program Files 根本身属于系统根");
            let sub = root.join("LanSync-nonexistent-subdir-for-unit-test");
            assert!(
                !is_broad_or_system_dir(&sub),
                "Program Files 下的 LanSync 子目录不能算系统根而跳过数据 ACL 收紧"
            );
        }
    }

    #[test]
    fn worker_panic_and_error_report_nonzero_service_exit_code() {
        assert_eq!(stopped_status_codes(true), (NO_ERROR, 0));
        let (win32, specific) = stopped_status_codes(false);
        assert_ne!(win32, NO_ERROR, "失败/崩溃绝不能向 SCM 报 NO_ERROR(0)");
        assert_eq!(win32, ERROR_SERVICE_SPECIFIC_ERROR);
        assert_eq!(specific, 1);

        let ok_thread = std::thread::spawn(|| true).join();
        assert!(worker_join_ok(ok_thread));
        let err_thread = std::thread::spawn(|| false).join();
        assert!(!worker_join_ok(err_thread));
        let panic_thread = std::thread::spawn(|| -> bool { panic!("模拟服务 worker panic") }).join();
        assert!(!worker_join_ok(panic_thread), "join 返回 Err(panic) 必须判失败");
    }
}
