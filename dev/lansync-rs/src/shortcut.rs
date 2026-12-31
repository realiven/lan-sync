//! 桌面快捷方式：原生 IShellLinkW + IPersistFile，不调用 PowerShell。
//!
//! 只允许正式发布 exe 创建；`.runtime/`、`target/`、`dist/` 下的测试/开发产物
//! 一律拒绝，避免测试污染用户桌面。

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::UI::Shell::{
    SHChangeNotify, SHGetFolderPathW, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_IDLIST,
    SHCNF_PATHW, CSIDL_DESKTOPDIRECTORY,
};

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
    create_impl(None)
}

/// 数据目录里的“已处理过桌面快捷方式”标记。
/// 有标记就不再自动写桌面：用户手动删掉图标后，下次启动不会又冒出来。
const SHORTCUT_MARKER: &str = ".shortcut-created";

/// 数据目录里快捷方式引用的图标文件（由 `write_icon` 写入）。
const SHORTCUT_ICON: &str = "lansync-shortcut.ico";

/// 覆盖升级后内嵌图标可能已变化：快捷方式标记命中、不再重建时，
/// 仍要把数据目录里的图标文件刷新成当前版本，否则桌面一直显示旧图标。
/// 只在图标文件已存在时刷新（没有快捷方式引用就不凭空创建）；内容一致不写盘。
fn refresh_icon(data_dir: &Path) -> bool {
    let path = data_dir.join(SHORTCUT_ICON);
    match std::fs::read(&path) {
        Ok(old) if old != crate::assets::ICON_ICO => {
            if write_icon(data_dir).is_err() {
                return false;
            }
            // 只覆盖 ico 内容不会让 Explorer 的图标缓存失效：正式程序启动时
            // 显式通知资源管理器重读图标；测试进程不发通知，避免影响真实桌面。
            if packaged_exe().is_ok() {
                if let Ok(lnk) = shortcut_path() {
                    notify_icon_changed(&path, &lnk);
                }
            }
            true
        }
        _ => false,
    }
}

/// 通知资源管理器重新读取某个文件（图标或快捷方式）的显示信息。
fn notify_shell_item(path: &Path) {
    let wide_path = wide(&path.to_string_lossy());
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM as i32,
            SHCNF_PATHW,
            wide_path.as_ptr() as *const core::ffi::c_void,
            std::ptr::null(),
        );
    }
}

/// 图标文件或快捷方式变化后，让资源管理器重新取图并刷新桌面图标缓存。
fn notify_icon_changed(icon: &Path, lnk: &Path) {
    notify_shell_item(icon);
    if lnk.is_file() {
        notify_shell_item(lnk);
    }
    // 单项通知之外再广播一次关联图标变更，避免旧缓存继续按快捷方式路径命中。
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

/// 每个数据目录首次启动时自检桌面快捷方式一次。
///
/// - 全新安装：桌面没有图标时创建一个；
/// - 覆盖升级换了程序目录：旧 `LanSync.lnk` 仍指向旧 exe，这里重写成当前 exe；
/// - 覆盖升级后内嵌图标变化：标记命中也会把数据目录里的图标文件刷新成当前版本；
/// - 成功后写标记，之后不再自动改动桌面。
///
/// 仅在用户交互模式调用；服务/后台启动不碰桌面。
pub fn ensure_on_start(data_dir: &Path) -> Result<Option<PathBuf>> {
    // 图标文件先跟当前版本对齐：不重建快捷方式时桌面也要换上新图标。
    refresh_icon(data_dir);
    let marker = data_dir.join(SHORTCUT_MARKER);
    let exe = std::env::current_exe()?;
    if let Ok(saved) = std::fs::read_to_string(&marker) {
        // 标记记录创建时的 exe 路径：路径没变就尊重用户是否手动删过图标；
        // 便携目录被移动/复制导致 exe 路径变化时自动修复快捷方式目标。
        let saved = saved.trim();
        // 旧版标记文件只写 "1"：继续尊重用户已处理过图标的选择；
        // 新版标记记录创建时的 exe 路径，路径没变才跳过。
        if saved == "1" || saved == exe.to_string_lossy() {
            return Ok(None);
        }
    }
    let lnk = create_with_icon(data_dir)?;
    // 标记写失败不影响快捷方式；下次启动会再试一次。
    let _ = std::fs::write(&marker, exe.to_string_lossy().as_bytes());
    Ok(Some(lnk))
}

/// 用数据目录里的独立 .ico 创建/修复快捷方式。
///
/// exe 目前没有内嵌 PE 图标资源，若快捷方式把图标指向 exe，桌面会显示
/// 空白图标。这里把程序内嵌的 ico 写到数据目录，快捷方式引用它。
pub fn create_with_icon(data_dir: &Path) -> Result<PathBuf> {
    let icon = write_icon(data_dir)?;
    create_impl(Some(&icon))
}

fn write_icon(data_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(SHORTCUT_ICON);
    std::fs::write(&path, crate::assets::ICON_ICO)?;
    Ok(path)
}

fn create_impl(icon: Option<&Path>) -> Result<PathBuf> {
    let exe = packaged_exe()?;
    let lnk = shortcut_path()?;
    let icon_path = icon.map(Path::to_path_buf).unwrap_or_else(|| exe.clone());
    create_lnk_at(&lnk, &exe, &icon_path)?;
    notify_icon_changed(&icon_path, &lnk);
    Ok(lnk)
}

/// 在指定位置创建/覆盖 `.lnk`（拆出来便于在临时目录做单元测试，不碰真实桌面）。
fn create_lnk_at(lnk: &Path, exe: &Path, icon_path: &Path) -> Result<()> {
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
            let icon_w = wide(&icon_path.to_string_lossy());
            let hr_path = set_path(link, exe_w.as_ptr());
            let hr_dir = set_workdir(link, dir_w.as_ptr());
            let hr_icon = set_icon(link, icon_w.as_ptr(), 0);
            // setter 失败时不要继续 Save 并谎报成功（会生成目标错误的 .lnk）。
            if hr_path < 0 || hr_dir < 0 || hr_icon < 0 {
                result = Err(anyhow!(
                    "设置快捷方式属性失败（path=0x{:08x} workdir=0x{:08x} icon=0x{:08x}）",
                    hr_path as u32,
                    hr_dir as u32,
                    hr_icon as u32
                ));
            } else {
                let mut persist: *mut core::ffi::c_void = std::ptr::null_mut();
                if QueryInterface(link, &IID_IPERSISTFILE, &mut persist) >= 0 && !persist.is_null() {
                    let pvtbl = *(persist as *mut *const usize);
                    let save: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                        std::mem::transmute(*pvtbl.add(VTBL_PERSIST_SAVE));
                    let lnk_w = wide(&lnk.to_string_lossy());
                    if save(persist, lnk_w.as_ptr(), 1) >= 0 {
                        result = Ok(());
                    }
                    Release(persist);
                }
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
    // 只有正式发布程序才允许删除桌面快捷方式：开发/测试副本（target、dist、.runtime）
    // 点一下「卸载」不能顺手删掉用户在用的那份安装。
    if packaged_exe().is_err() {
        return false;
    }
    let Ok(path) = shortcut_path() else {
        return false;
    };
    std::fs::remove_file(path).is_ok()
}

#[allow(non_snake_case)]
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

#[allow(non_snake_case)]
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

    #[test]
    fn ensure_on_start_skips_when_marker_exists() {
        // 用户已经处理过桌面图标（或主动删掉）后，不再自动补建。
        let dir = crate::testutil::test_dir("shortcut-marker");
        std::fs::write(dir.join(SHORTCUT_MARKER), b"1\n").unwrap();
        assert!(ensure_on_start(&dir).unwrap().is_none());
    }

    #[test]
    fn ensure_on_start_refreshes_stale_icon_when_marker_exists() {
        // 覆盖升级后内嵌图标变了：标记命中不重建快捷方式，但数据目录里的图标文件要刷新。
        let dir = crate::testutil::test_dir("shortcut-icon-refresh");
        std::fs::write(dir.join(SHORTCUT_MARKER), b"1\n").unwrap();
        // 没有图标文件时不凭空创建。
        assert!(ensure_on_start(&dir).unwrap().is_none());
        assert!(!dir.join(SHORTCUT_ICON).exists());
        // 旧版本留下的图标文件 → 刷新为当前内嵌图标。
        std::fs::write(dir.join(SHORTCUT_ICON), b"old-blue-icon").unwrap();
        assert!(ensure_on_start(&dir).unwrap().is_none());
        assert_eq!(
            std::fs::read(dir.join(SHORTCUT_ICON)).unwrap(),
            crate::assets::ICON_ICO
        );
        // 已是最新时不再写盘。
        assert!(!refresh_icon(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_on_start_rejects_test_exe_without_marker() {
        // 测试/开发副本即使没有标记也不能碰真实桌面，更不能写标记。
        let dir = crate::testutil::test_dir("shortcut-reject");
        assert!(ensure_on_start(&dir).is_err());
        assert!(!dir.join(SHORTCUT_MARKER).exists());
    }

    #[test]
    fn create_lnk_writes_shell_link_in_temp_dir_and_can_overwrite() {
        let dir = crate::testutil::test_dir("shortcut-create");
        let lnk = dir.join("LanSync.lnk");
        let exe = PathBuf::from(r"C:\Program Files\LanSync\lan-sync.exe");
        create_lnk_at(&lnk, &exe, &exe).unwrap();
        let first = std::fs::metadata(&lnk).unwrap().len();
        assert!(first > 0, "应生成非空 .lnk 文件");
        // 覆盖升级换路径：再次创建应更新同一快捷方式，不产生第二份。
        let exe2 = PathBuf::from(r"D:\Apps\LanSync\lan-sync.exe");
        create_lnk_at(&lnk, &exe2, &exe2).unwrap();
        assert!(lnk.is_file());
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".lnk"))
            .count();
        assert_eq!(count, 1, "只应有一个 LanSync.lnk");
        // 用 IShellLink/IPersistFile 重新加载，核对目标/工作目录/图标确实写入。
        unsafe {
            assert!(CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0);
            let mut link: *mut core::ffi::c_void = std::ptr::null_mut();
            assert!(
                CoCreateInstance(
                    &CLSID_SHELLLINK,
                    std::ptr::null_mut(),
                    CLSCTX_ALL,
                    &IID_ISHELLLINKW,
                    &mut link,
                ) >= 0
            );
            let mut persist: *mut core::ffi::c_void = std::ptr::null_mut();
            assert!(QueryInterface(link, &IID_IPERSISTFILE, &mut persist) >= 0);
            let pvtbl = *(persist as *mut *const usize);
            let load: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                std::mem::transmute(*pvtbl.add(5));
            let lnk_w = wide(&lnk.to_string_lossy());
            assert!(load(persist, lnk_w.as_ptr(), 0) >= 0, "IPersistFile::Load 应成功");
            let vtbl = *(link as *mut *const usize);
            let get_path: extern "system" fn(
                *mut core::ffi::c_void,
                *mut u16,
                i32,
                *mut core::ffi::c_void,
                u32,
            ) -> i32 = std::mem::transmute(*vtbl.add(3));
            let get_workdir: extern "system" fn(*mut core::ffi::c_void, *mut u16, i32) -> i32 =
                std::mem::transmute(*vtbl.add(8));
            let get_icon: extern "system" fn(*mut core::ffi::c_void, *mut u16, i32, *mut i32) -> i32 =
                std::mem::transmute(*vtbl.add(16));
            let mut path_buf = [0u16; 600];
            assert!(get_path(link, path_buf.as_mut_ptr(), 600, std::ptr::null_mut(), 0) >= 0);
            let restored_exe = String::from_utf16_lossy(
                &path_buf[..path_buf.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            let mut dir_buf = [0u16; 600];
            assert!(get_workdir(link, dir_buf.as_mut_ptr(), 600) >= 0);
            let restored_dir = String::from_utf16_lossy(
                &dir_buf[..dir_buf.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            let mut icon_buf = [0u16; 600];
            let mut icon_index = 0i32;
            assert!(get_icon(link, icon_buf.as_mut_ptr(), 600, &mut icon_index) >= 0);
            let restored_icon = String::from_utf16_lossy(
                &icon_buf[..icon_buf.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            assert_eq!(restored_exe, exe2.to_string_lossy());
            assert_eq!(restored_dir, r"D:\Apps\LanSync");
            assert_eq!(restored_icon, exe2.to_string_lossy());
            Release(persist);
            Release(link);
            CoUninitialize();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
