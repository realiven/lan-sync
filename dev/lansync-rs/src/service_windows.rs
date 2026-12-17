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
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS,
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
            return Err(anyhow!("打开服务管理器失败（需要管理员权限）"));
        }
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(scm, name.as_ptr(), access);
        CloseServiceHandle(scm);
        if service.is_null() {
            return Err(anyhow!("服务 {SERVICE_NAME} 未安装"));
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
    let _ = std::fs::remove_file(
        crate::util::portable_data_dir()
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
    let path = crate::util::portable_data_dir()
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

pub fn stop_service() -> Result<String> {
    let service = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)?;
    unsafe {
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

/// 对服务程序/数据目录应用显式收紧 ACL。
pub fn tighten_directory_acl(path: &Path) -> Result<()> {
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

pub fn install(data_dir: &Path) -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("注册 Windows 服务需要管理员权限，请右键以管理员身份运行"));
    }
    let exe = std::env::current_exe()?;
    std::fs::create_dir_all(data_dir)?;
    // 显式收紧数据目录与程序目录权限：Service 以 LocalSystem 运行，目录不能被
    // 普通用户写入，否则同机用户可替换 exe/配置提权。
    tighten_directory_acl(data_dir)?;
    if let Some(dir) = exe.parent() {
        // 跳过磁盘根目录，避免误改整个盘的根 ACL。
        if dir.parent().is_some() {
            tighten_directory_acl(dir)?;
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
                return Err(anyhow!("创建服务失败（错误码 {code}）"));
            }
            service = OpenServiceW(scm, name.as_ptr(), SERVICE_ALL_ACCESS);
            if service.is_null() {
                let code = GetLastError();
                CloseServiceHandle(scm);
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
    start_service()?;
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("卸载 Windows 服务需要管理员权限"));
    }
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
                let _ = crate::shortcut::remove();
                remove_user_autostart();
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
    Ok(())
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