//! 桌面快捷方式：原生 IShellLinkW + IPersistFile，不调用 PowerShell。
//!
//! 只允许正式发布 exe 创建；`.runtime/`、`target/`、`dist/` 下的测试/开发产物
//! 一律拒绝，避免测试污染用户桌面。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::UI::Shell::{SHGetFolderPathW, CSIDL_DESKTOPDIRECTORY};

use windows_sys::core::GUID;

const CLSID_SHELLLINK: GUID = GUID {
    data1: 0x00021401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELLLINKW: GUID = GUID {
    data1: 0x000214F9,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSISTFILE: GUID = GUID {
    data1: 0x0000010b,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const VTBL_SET_WORKDIR: usize = 9;
const VTBL_SET_ICON: usize = 17;
const VTBL_SET_PATH: usize = 20;
const VTBL_PERSIST_SAVE: usize = 6;

pub const SHORTCUT_NAME: &str = "LanSync.lnk";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn desktop_dir() -> Option<PathBuf> {
    let mut buffer = [0u16; 260];
    unsafe {
        let hr = SHGetFolderPathW(
            std::ptr::null_mut(),
            CSIDL_DESKTOPDIRECTORY as i32,
            std::ptr::null_mut(),
            0,
            buffer.as_mut_ptr(),
        );
        if hr < 0 {
            return None;
        }
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..len])))
}

/// 正式 exe 才允许创建快捷方式。
pub fn packaged_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name != "lan-sync.exe" && name != "lansync.exe" {
        return Err(anyhow!("当前不是正式发布程序，不创建桌面快捷方式"));
    }
    let text = exe.to_string_lossy().to_ascii_lowercase();
    if text.contains(".runtime")
        || text.contains("\\target\\")
        || text.contains("/target/")
        || text.contains("\\dist\\")
        || text.contains("/dist/")
    {
        return Err(anyhow!("测试/构建目录中的程序不创建桌面快捷方式"));
    }
    Ok(exe)
}

pub fn shortcut_path() -> Result<PathBuf> {
    let desktop = desktop_dir().ok_or_else(|| anyhow!("无法定位桌面目录"))?;
    Ok(desktop.join(SHORTCUT_NAME))
}

pub fn create() -> Result<PathBuf> {
    let exe = packaged_exe()?;
    let lnk = shortcut_path()?;
    if lnk.exists() {
        return Ok(lnk);
    }
    let workdir = exe.parent().unwrap_or_else(|| Path::new("."));
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let created = hr >= 0;
        if hr < 0 {
            return Err(anyhow!("COM 初始化失败"));
        }
        let mut link: *mut core::ffi::c_void = std::ptr::null_mut();
        let ok = CoCreateInstance(
            &CLSID_SHELLLINK,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_ISHELLLINKW,
            &mut link,
        ) >= 0;
        let mut result = Err(anyhow!("创建快捷方式对象失败"));
        if ok && !link.is_null() {
            let vtbl = *(link as *mut *const usize);
            let set_path: extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_PATH));
            let set_workdir: extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_WORKDIR));
            let set_icon: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_ICON));
            let exe_w = wide(&exe.to_string_lossy());
            let dir_w = wide(&workdir.to_string_lossy());
            let icon_w = wide(&exe.to_string_lossy());
            set_path(link, exe_w.as_ptr());
            set_workdir(link, dir_w.as_ptr());
            set_icon(link, icon_w.as_ptr(), 0);

            let mut persist: *mut core::ffi::c_void = std::ptr::null_mut();
            if QueryInterface(link, &IID_IPERSISTFILE, &mut persist) >= 0 && !persist.is_null() {
                let pvtbl = *(persist as *mut *const usize);
                let save: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                    std::mem::transmute(*pvtbl.add(VTBL_PERSIST_SAVE));
                let lnk_w = wide(&lnk.to_string_lossy());
                if save(persist, lnk_w.as_ptr(), 1) >= 0 {
                    result = Ok(lnk.clone());
                }
                Release(persist);
            }
            Release(link);
        }
        if created {
            CoUninitialize();
        }
        result
    }
}

pub fn remove() -> bool {
    let Ok(path) = shortcut_path() else {
        return false;
    };
    std::fs::remove_file(path).is_ok()
}

/// 首次运行创建（失败不写 marker，下次会重试）。
pub fn ensure_first_run(data_dir: &Path) {
    let marker = data_dir.join("desktop_shortcut.marker");
    if marker.exists() {
        return;
    }
    if create().is_ok() {
        let _ = std::fs::write(marker, b"created\n");
    }
}

unsafe fn QueryInterface(
    object: *mut core::ffi::c_void,
    iid: &GUID,
    out: *mut *mut core::ffi::c_void,
) -> i32 {
    let vtbl = *(object as *mut *const usize);
    let f: extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32 = std::mem::transmute(*vtbl);
    f(object, iid, out)
}

unsafe fn Release(object: *mut core::ffi::c_void) {
    let vtbl = *(object as *mut *const usize);
    let f: extern "system" fn(*mut core::ffi::c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
    f(object);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exe_is_rejected() {
        // 单元测试进程在 target 目录下，必须被拒绝。
        assert!(packaged_exe().is_err());
    }
}