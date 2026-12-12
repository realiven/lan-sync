//! Windows 服务：注册/卸载/启停/状态，以及 SCM 服务宿主。
//!
//! 服务名固定 `LanSync`（与旧安装一致，改名会失联）；数据目录默认
//! `C:\ProgramData\LanSync`。注册需要管理员权限。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_EXISTS, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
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
        CloseServiceHandle(service);
    }
    Ok(status())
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
    Ok(status())
}

pub fn install(data_dir: &Path) -> Result<()> {
    if !is_admin() {
        return Err(anyhow!("注册 Windows 服务需要管理员权限，请右键以管理员身份运行"));
    }
    let exe = std::env::current_exe()?;
    let bin_path = format!(
        "\"{}\" --service --data-dir \"{}\"",
        exe.display(),
        data_dir.display()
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
    let _ = start_service();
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
        "\"{}\" --background --data-dir \"{}\"",
        exe.display(),
        data_dir.display()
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

unsafe extern "system" fn service_main(
    _argc: u32,
    _argv: *mut windows_sys::core::PWSTR,
) {
    let name = wide(SERVICE_NAME);
    let status_handle = RegisterServiceCtrlHandlerExW(
        name.as_ptr(),
        Some(control_handler),
        std::ptr::null(),
    );
    if status_handle.is_null() {
        return;
    }
    let stop_event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if stop_event.is_null() {
        set_status(status_handle, SERVICE_STOPPED, 0, 0, 0);
        return;
    }
    STOP_EVENT.store(stop_event as isize, Ordering::SeqCst);
    set_status(status_handle, SERVICE_START_PENDING, 1, 5000, 0);

    let data_dir = DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(crate::util::programdata_dir);
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), String>>();
    let stop_event_isize = stop_event as isize;
    let worker = std::thread::Builder::new()
        .name("lansync-service".into())
        .spawn(move || {
            let result = run_service_worker(data_dir, stop_event_isize, ready_tx.clone());
            if let Err(err) = &result {
                logging::error("lansync.service", &format!("服务运行失败：{err:#}"));
            }
        })
        .ok();

    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {
            set_status(status_handle, SERVICE_RUNNING, 0, 0, SERVICE_ACCEPT_STOP);
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            set_status(status_handle, SERVICE_STOPPED, 0, 0, 0);
        }
        Ok(Err(err)) => {
            logging::error("lansync.service", &format!("服务启动失败：{err}"));
            unsafe {
                SetEvent(stop_event);
            }
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            set_status(
                status_handle,
                SERVICE_STOPPED,
                0,
                0,
                0,
            );
        }
        Err(_) => {
            logging::error("lansync.service", "服务启动超时");
            unsafe {
                SetEvent(stop_event);
            }
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            set_status(status_handle, SERVICE_STOPPED, 0, 0, 0);
        }
    }
}

unsafe extern "system" fn control_handler(
    _control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    if event_type == SERVICE_CONTROL_STOP || event_type == SERVICE_CONTROL_SHUTDOWN {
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
        let cfg = Config::load(&data_dir)?;
        logging::init(&cfg.log_dir(), false);
        let host = Orchestrator::new(cfg, "service", true, None, 5.0)?;
        host.start()?;
        let web = WebUI::start(std::sync::Arc::clone(&host)).ok();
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

    #[test]
    fn service_name_is_stable() {
        assert_eq!(SERVICE_NAME, "LanSync");
    }

    #[test]
    fn status_never_panics() {
        let _ = status();
    }
}