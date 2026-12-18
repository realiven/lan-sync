//! 系统 SQLite 的薄封装。
//!
//! 不引入 bundled SQLite（需要 C 编译器），改为运行时加载 Windows 自带的
//! `winsqlite3.dll`。只暴露本项目需要的 API：打开/执行/预编译语句/绑定/
//! 逐行读取/备份。所有访问由上层 `Store` 的互斥锁串行化。

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, Result};

const SQLITE_OK: c_int = 0;
const SQLITE_BUSY: c_int = 5;
const SQLITE_LOCKED: c_int = 6;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READWRITE: c_int = 0x2;
const SQLITE_OPEN_CREATE: c_int = 0x4;

pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;
pub const SQLITE_NULL: c_int = 5;

type Handle = *mut c_void;
type StmtHandle = *mut c_void;

type OpenV2 = unsafe extern "C" fn(*const c_char, *mut Handle, c_int, *const c_char) -> c_int;
type CloseV2 = unsafe extern "C" fn(Handle) -> c_int;
type ErrMsg = unsafe extern "C" fn(Handle) -> *const c_char;
type BusyTimeout = unsafe extern "C" fn(Handle, c_int) -> c_int;
type Exec = unsafe extern "C" fn(
    Handle,
    *const c_char,
    *mut c_void,
    *mut c_void,
    *mut *mut c_char,
) -> c_int;
type Free = unsafe extern "C" fn(*mut c_void);
type PrepareV2 =
    unsafe extern "C" fn(Handle, *const c_char, c_int, *mut StmtHandle, *mut *const c_char) -> c_int;
type Step = unsafe extern "C" fn(StmtHandle) -> c_int;
type Finalize = unsafe extern "C" fn(StmtHandle) -> c_int;
type Reset = unsafe extern "C" fn(StmtHandle) -> c_int;
type ClearBindings = unsafe extern "C" fn(StmtHandle) -> c_int;
type BindText =
    unsafe extern "C" fn(StmtHandle, c_int, *const c_char, c_int, isize) -> c_int;
type BindInt64 = unsafe extern "C" fn(StmtHandle, c_int, i64) -> c_int;
type BindDouble = unsafe extern "C" fn(StmtHandle, c_int, f64) -> c_int;
type BindNull = unsafe extern "C" fn(StmtHandle, c_int) -> c_int;
type ColumnType = unsafe extern "C" fn(StmtHandle, c_int) -> c_int;
type ColumnInt64 = unsafe extern "C" fn(StmtHandle, c_int) -> i64;
type ColumnDouble = unsafe extern "C" fn(StmtHandle, c_int) -> f64;
type ColumnText = unsafe extern "C" fn(StmtHandle, c_int) -> *const u8;
type ColumnBytes = unsafe extern "C" fn(StmtHandle, c_int) -> c_int;
type Changes = unsafe extern "C" fn(Handle) -> c_int;
type LastInsertRowid = unsafe extern "C" fn(Handle) -> i64;
type BackupInit =
    unsafe extern "C" fn(Handle, *const c_char, Handle, *const c_char) -> *mut c_void;
type BackupStep = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type BackupFinish = unsafe extern "C" fn(*mut c_void) -> c_int;
type LibVersion = unsafe extern "C" fn() -> *const c_char;

struct Api {
    open_v2: OpenV2,
    close_v2: CloseV2,
    errmsg: ErrMsg,
    busy_timeout: BusyTimeout,
    exec: Exec,
    free: Free,
    prepare_v2: PrepareV2,
    step: Step,
    finalize: Finalize,
    reset: Reset,
    clear_bindings: ClearBindings,
    bind_text: BindText,
    bind_int64: BindInt64,
    bind_double: BindDouble,
    bind_null: BindNull,
    column_type: ColumnType,
    column_int64: ColumnInt64,
    column_double: ColumnDouble,
    column_text: ColumnText,
    column_bytes: ColumnBytes,
    changes: Changes,
    last_insert_rowid: LastInsertRowid,
    backup_init: BackupInit,
    backup_step: BackupStep,
    backup_finish: BackupFinish,
    libversion: LibVersion,
}

static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api> {
    match API.get_or_init(load_api) {
        Ok(api) => Ok(api),
        Err(err) => Err(anyhow!(err.clone())),
    }
}

#[cfg(windows)]
fn load_api() -> std::result::Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let name: Vec<u16> = "winsqlite3.dll\0".encode_utf16().collect();
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() {
        return Err("无法加载系统 SQLite（winsqlite3.dll）".to_string());
    }

    macro_rules! sym {
        ($name:literal, $ty:ty) => {{
            let raw = unsafe {
                GetProcAddress(module, concat!($name, "\0").as_ptr() as *const u8)
            };
            match raw {
                Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                None => return Err(format!("winsqlite3.dll 缺少导出：{}", $name)),
            }
        }};
    }

    Ok(Api {
        open_v2: sym!("sqlite3_open_v2", OpenV2),
        close_v2: sym!("sqlite3_close_v2", CloseV2),
        errmsg: sym!("sqlite3_errmsg", ErrMsg),
        busy_timeout: sym!("sqlite3_busy_timeout", BusyTimeout),
        exec: sym!("sqlite3_exec", Exec),
        free: sym!("sqlite3_free", Free),
        prepare_v2: sym!("sqlite3_prepare_v2", PrepareV2),
        step: sym!("sqlite3_step", Step),
        finalize: sym!("sqlite3_finalize", Finalize),
        reset: sym!("sqlite3_reset", Reset),
        clear_bindings: sym!("sqlite3_clear_bindings", ClearBindings),
        bind_text: sym!("sqlite3_bind_text", BindText),
        bind_int64: sym!("sqlite3_bind_int64", BindInt64),
        bind_double: sym!("sqlite3_bind_double", BindDouble),
        bind_null: sym!("sqlite3_bind_null", BindNull),
        column_type: sym!("sqlite3_column_type", ColumnType),
        column_int64: sym!("sqlite3_column_int64", ColumnInt64),
        column_double: sym!("sqlite3_column_double", ColumnDouble),
        column_text: sym!("sqlite3_column_text", ColumnText),
        column_bytes: sym!("sqlite3_column_bytes", ColumnBytes),
        changes: sym!("sqlite3_changes", Changes),
        last_insert_rowid: sym!("sqlite3_last_insert_rowid", LastInsertRowid),
        backup_init: sym!("sqlite3_backup_init", BackupInit),
        backup_step: sym!("sqlite3_backup_step", BackupStep),
        backup_finish: sym!("sqlite3_backup_finish", BackupFinish),
        libversion: sym!("sqlite3_libversion", LibVersion),
    })
}

#[cfg(not(windows))]
fn load_api() -> std::result::Result<Api, String> {
    Err("LanSync 的 SQLite 封装仅支持 Windows".to_string())
}

pub fn libversion() -> String {
    match api() {
        Ok(api) => unsafe {
            let ptr = (api.libversion)();
            if ptr.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        },
        Err(err) => err.to_string(),
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

pub struct Db {
    handle: Handle,
}

// 所有语句都由上层持锁串行执行；这里只放宽 Send 限制给 Store 的 Mutex。
unsafe impl Send for Db {}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let api = api()?;
        let text = path.to_string_lossy().into_owned();
        let c_path = CString::new(text.as_bytes())
            .map_err(|_| anyhow!("SQLite 路径包含非法字符：{}", path.display()))?;
        let mut handle: Handle = std::ptr::null_mut();
        let rc = unsafe {
            (api.open_v2)(
                c_path.as_ptr(),
                &mut handle,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                std::ptr::null(),
            )
        };
        if rc != SQLITE_OK || handle.is_null() {
            let message = if handle.is_null() {
                format!("打开数据库失败（sqlite rc={rc}）")
            } else {
                unsafe { err_text(api, handle) }
            };
            if !handle.is_null() {
                unsafe {
                    (api.close_v2)(handle);
                }
            }
            return Err(anyhow!(message));
        }
        let db = Self { handle };
        unsafe {
            (api.busy_timeout)(db.handle, 15_000);
        }
        db.exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;")?;
        Ok(db)
    }

    pub fn exec(&self, sql: &str) -> Result<()> {
        let api = api()?;
        let c_sql = CString::new(sql).map_err(|_| anyhow!("SQL 包含 NUL"))?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let rc = unsafe {
            (api.exec)(
                self.handle,
                c_sql.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut err_ptr,
            )
        };
        if rc != SQLITE_OK {
            let message = if err_ptr.is_null() {
                unsafe { err_text(api, self.handle) }
            } else {
                let text = unsafe { CStr::from_ptr(err_ptr) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { (api.free)(err_ptr as *mut c_void) };
                text
            };
            return Err(anyhow!(message));
        }
        if !err_ptr.is_null() {
            unsafe { (api.free)(err_ptr as *mut c_void) };
        }
        Ok(())
    }

    pub fn prepare(&self, sql: &str) -> Result<Stmt<'_>> {
        let api = api()?;
        let c_sql = CString::new(sql).map_err(|_| anyhow!("SQL 包含 NUL"))?;
        let mut stmt: StmtHandle = std::ptr::null_mut();
        let rc = unsafe {
            (api.prepare_v2)(
                self.handle,
                c_sql.as_ptr(),
                -1,
                &mut stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK {
            return Err(anyhow!(unsafe { err_text(api, self.handle) }));
        }
        Ok(Stmt { db: self, handle: stmt })
    }

    pub fn changes(&self) -> i64 {
        match api() {
            Ok(api) => unsafe { (api.changes)(self.handle) as i64 },
            Err(_) => 0,
        }
    }

    pub fn last_insert_rowid(&self) -> i64 {
        match api() {
            Ok(api) => unsafe { (api.last_insert_rowid)(self.handle) },
            Err(_) => 0,
        }
    }

    /// 用 SQLite 在线备份 API 复制整库（旧 base 表迁移前留一份可回滚副本）。
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        let result = self.backup_to_inner(dest);
        if result.is_err() {
            // 失败时清掉创建了一半的目标库及 WAL/SHM 边车文件，避免留下空 .bak。
            let _ = std::fs::remove_file(dest);
            let mut sidecar = dest.as_os_str().to_os_string();
            sidecar.push("-wal");
            let _ = std::fs::remove_file(&sidecar);
            let mut shm = dest.as_os_str().to_os_string();
            shm.push("-shm");
            let _ = std::fs::remove_file(&shm);
        }
        result
    }

    fn backup_to_inner(&self, dest: &Path) -> Result<()> {
        let api = api()?;
        let dest_db = Db::open(dest)?;
        let main = CString::new("main").expect("cstring");
        let backup = unsafe {
            (api.backup_init)(
                dest_db.handle,
                main.as_ptr(),
                self.handle,
                main.as_ptr(),
            )
        };
        if backup.is_null() {
            return Err(anyhow!("创建数据库备份失败"));
        }
        let mut rc;
        let mut busy_retries = 0u32;
        loop {
            rc = unsafe { (api.backup_step)(backup, -1) };
            if rc == SQLITE_DONE {
                break;
            }
            // 源库被写事务占用时备份返回 BUSY/LOCKED；短暂退避重试，而不是立刻失败。
            if (rc == SQLITE_BUSY || rc == SQLITE_LOCKED) && busy_retries < 40 {
                busy_retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
                continue;
            }
            if rc != SQLITE_OK && rc != SQLITE_ROW + 1 {
                break;
            }
        }
        let finish = unsafe { (api.backup_finish)(backup) };
        if rc != SQLITE_DONE || finish != SQLITE_OK {
            return Err(anyhow!(
                "数据库备份失败：{}",
                unsafe { err_text(api, dest_db.handle) }
            ));
        }
        Ok(())
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe {
                (api.close_v2)(self.handle);
            }
        }
    }
}

unsafe fn err_text(api: &Api, handle: Handle) -> String {
    if handle.is_null() {
        return "SQLite 错误".to_string();
    }
    let ptr = unsafe { (api.errmsg)(handle) };
    if ptr.is_null() {
        "SQLite 错误".to_string()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
    }
}

pub struct Stmt<'a> {
    db: &'a Db,
    handle: StmtHandle,
}

impl<'a> Stmt<'a> {
    pub fn bind(&mut self, index: i32, value: &Value) -> Result<()> {
        let api = api()?;
        let rc = unsafe {
            match value {
                Value::Null => (api.bind_null)(self.handle, index),
                Value::Integer(v) => (api.bind_int64)(self.handle, index, *v),
                Value::Real(v) => (api.bind_double)(self.handle, index, *v),
                Value::Text(v) => (api.bind_text)(
                    self.handle,
                    index,
                    v.as_ptr() as *const c_char,
                    v.len() as c_int,
                    -1, // SQLITE_TRANSIENT：SQLite 自己复制一份
                ),
            }
        };
        if rc != SQLITE_OK {
            return Err(anyhow!(unsafe { err_text(api, self.db.handle) }));
        }
        Ok(())
    }

    pub fn bind_all(&mut self, values: &[Value]) -> Result<()> {
        for (i, value) in values.iter().enumerate() {
            self.bind(i as i32 + 1, value)?;
        }
        Ok(())
    }

    pub fn step(&mut self) -> Result<bool> {
        let api = api()?;
        let rc = unsafe { (api.step)(self.handle) };
        match rc {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(anyhow!(unsafe { err_text(api, self.db.handle) })),
        }
    }

    pub fn reset(&mut self) -> Result<()> {
        let api = api()?;
        unsafe {
            (api.reset)(self.handle);
            (api.clear_bindings)(self.handle);
        }
        Ok(())
    }

    pub fn column_type(&self, index: i32) -> c_int {
        match api() {
            Ok(api) => unsafe { (api.column_type)(self.handle, index) },
            Err(_) => SQLITE_NULL,
        }
    }

    pub fn column_i64(&self, index: i32) -> i64 {
        match api() {
            Ok(api) => unsafe { (api.column_int64)(self.handle, index) },
            Err(_) => 0,
        }
    }

    pub fn column_f64(&self, index: i32) -> f64 {
        match api() {
            Ok(api) => unsafe { (api.column_double)(self.handle, index) },
            Err(_) => 0.0,
        }
    }

    pub fn column_text(&self, index: i32) -> Option<String> {
        let api = api().ok()?;
        let ptr = unsafe { (api.column_text)(self.handle, index) };
        if ptr.is_null() {
            return None;
        }
        let len = unsafe { (api.column_bytes)(self.handle, index) } as usize;
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    pub fn column_string(&self, index: i32) -> String {
        self.column_text(index).unwrap_or_default()
    }
}

impl Drop for Stmt<'_> {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe {
                (api.finalize)(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_and_query() {
        let dir = crate::testutil::test_dir("sqlite");
        let db = Db::open(&dir.join("t.db")).unwrap();
        db.exec("CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        db.exec("INSERT INTO t VALUES('中文', 42);").unwrap();
        let mut stmt = db.prepare("SELECT a, b FROM t").unwrap();
        assert!(stmt.step().unwrap());
        assert_eq!(stmt.column_string(0), "中文");
        assert_eq!(stmt.column_i64(1), 42);
        assert!(!stmt.step().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_copies_rows() {
        let dir = crate::testutil::test_dir("sqlite-backup");
        let src = Db::open(&dir.join("src.db")).unwrap();
        src.exec("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES(7);")
            .unwrap();
        src.backup_to(&dir.join("dst.db")).unwrap();
        let dst = Db::open(&dir.join("dst.db")).unwrap();
        let mut stmt = dst.prepare("SELECT x FROM t").unwrap();
        assert!(stmt.step().unwrap());
        assert_eq!(stmt.column_i64(0), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }
}