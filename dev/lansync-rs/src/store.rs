//! SQLite 台账：文件/墓碑/每对端基线/对端/冲突/历史/meta。
//!
//! 表结构与 Python 版完全一致，Rust 版可以直接接管现有 `state.db`。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use chrono::Local;
use serde::Serialize;

use crate::sqlite::{Db, Stmt, Value};
use crate::util::now_ns;

const SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    folder_id  TEXT NOT NULL,
    relpath    TEXT NOT NULL,
    size       INTEGER NOT NULL,
    mtime_ns   INTEGER NOT NULL,
    hash       TEXT NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);

CREATE TABLE IF NOT EXISTS tombstones (
    folder_id     TEXT NOT NULL,
    relpath       TEXT NOT NULL,
    deleted_at_ns INTEGER NOT NULL,
    last_hash     TEXT NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);

-- 上次“本机与某个对端”达成一致的内容 hash，用于三方比较。
-- peer_id 不能省：3 台以上设备时，与 B 的基线不能拿去裁决与 C 的差异。
CREATE TABLE IF NOT EXISTS base (
    folder_id TEXT NOT NULL,
    peer_id   TEXT NOT NULL,
    relpath   TEXT NOT NULL,
    hash      TEXT NOT NULL,
    PRIMARY KEY (folder_id, peer_id, relpath)
);

CREATE TABLE IF NOT EXISTS peers (
    device_id TEXT PRIMARY KEY,
    name      TEXT NOT NULL DEFAULT '',
    address   TEXT NOT NULL DEFAULT '',
    last_seen REAL NOT NULL DEFAULT 0,
    trusted   INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS conflicts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    folder_id     TEXT NOT NULL,
    relpath       TEXT NOT NULL,
    conflict_path TEXT NOT NULL,
    peer_device   TEXT NOT NULL DEFAULT '',
    created_at    REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS history (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    ts        REAL NOT NULL,
    folder_id TEXT NOT NULL,
    relpath   TEXT NOT NULL,
    direction TEXT NOT NULL,
    status    TEXT NOT NULL,
    size      INTEGER NOT NULL DEFAULT 0,
    detail    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_history_ts ON history(ts);
"#;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FileRecord {
    pub relpath: String,
    pub size: i64,
    pub mtime_ns: i64,
    pub hash: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Tombstone {
    pub relpath: String,
    pub deleted_at_ns: i64,
    pub last_hash: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Peer {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub last_seen: f64,
    pub trusted: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Conflict {
    pub id: i64,
    pub folder_id: String,
    pub relpath: String,
    pub conflict_path: String,
    pub peer_device: String,
    pub created_at: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct HistoryRecord {
    pub id: i64,
    pub ts: f64,
    pub folder_id: String,
    pub relpath: String,
    pub direction: String,
    pub status: String,
    pub size: i64,
    pub detail: String,
}

pub struct Store {
    db: Mutex<Db>,
    path: PathBuf,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Db::open(path)?;
        db.exec(SCHEMA)?;
        let store = Self {
            db: Mutex::new(db),
            path: path.to_path_buf(),
        };
        store.migrate_base_per_peer()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// v1.4.1 的 base 只有 (folder, relpath)，升级时补 peer 维度。
    fn migrate_base_per_peer(&self) -> Result<()> {
        let db = self.db.lock().unwrap();
        let columns = {
            let mut stmt = db.prepare("PRAGMA table_info(base)")?;
            let mut names = Vec::new();
            while stmt.step()? {
                names.push(stmt.column_string(1));
            }
            names
        };
        if columns.iter().any(|name| name == "peer_id") {
            return Ok(());
        }

        let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
        let file_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "state.db".to_string());
        let mut backup = self.path.with_file_name(format!("{file_name}.bak-v2-{stamp}"));
        let mut counter = 2;
        while backup.exists() {
            backup = self
                .path
                .with_file_name(format!("{file_name}.bak-v2-{stamp}-{counter}"));
            counter += 1;
        }
        // 备份失败不阻断启动；迁移本身在一个事务里，可安全重试。
        let _ = db.backup_to(&backup);

        db.exec("BEGIN IMMEDIATE")?;
        let migration = (|| -> Result<()> {
            db.exec("ALTER TABLE base RENAME TO base_legacy")?;
            db.exec(
                "CREATE TABLE base (
                    folder_id TEXT NOT NULL,
                    peer_id   TEXT NOT NULL,
                    relpath   TEXT NOT NULL,
                    hash      TEXT NOT NULL,
                    PRIMARY KEY (folder_id, peer_id, relpath))",
            )?;
            db.exec(
                "INSERT INTO base(folder_id, peer_id, relpath, hash)
                 SELECT folder_id, '', relpath, hash FROM base_legacy",
            )?;
            db.exec("DROP TABLE base_legacy")?;
            Ok(())
        })();
        match migration {
            Ok(()) => {
                db.exec("COMMIT")?;
                Ok(())
            }
            Err(err) => {
                let _ = db.exec("ROLLBACK");
                Err(err)
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().unwrap()
    }

    // ------------------------------------------------------------------ 文件台账
    pub fn get_cached_hash(
        &self,
        folder_id: &str,
        relpath: &str,
        size: i64,
        mtime_ns: i64,
    ) -> Result<Option<String>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT hash FROM files WHERE folder_id=? AND relpath=? AND size=? AND mtime_ns=?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(size),
            Value::Integer(mtime_ns),
        ])?;
        if stmt.step()? {
            Ok(stmt.column_text(0))
        } else {
            Ok(None)
        }
    }

    pub fn upsert_file(
        &self,
        folder_id: &str,
        relpath: &str,
        size: i64,
        mtime_ns: i64,
        hash: &str,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO files(folder_id, relpath, size, mtime_ns, hash, updated_at)
             VALUES(?,?,?,?,?,?)
             ON CONFLICT(folder_id, relpath) DO UPDATE SET
               size=excluded.size, mtime_ns=excluded.mtime_ns,
               hash=excluded.hash, updated_at=excluded.updated_at",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(size),
            Value::Integer(mtime_ns),
            Value::Text(hash.to_string()),
            Value::Real(crate::util::now_secs()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn upsert_files(&self, folder_id: &str, rows: &[FileRecord]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let db = self.lock();
        db.exec("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let mut stmt = db.prepare(
                "INSERT INTO files(folder_id, relpath, size, mtime_ns, hash, updated_at)
                 VALUES(?,?,?,?,?,?)
                 ON CONFLICT(folder_id, relpath) DO UPDATE SET
                   size=excluded.size, mtime_ns=excluded.mtime_ns,
                   hash=excluded.hash, updated_at=excluded.updated_at",
            )?;
            let now = crate::util::now_secs();
            for row in rows {
                stmt.reset()?;
                stmt.bind_all(&[
                    Value::Text(folder_id.to_string()),
                    Value::Text(row.relpath.clone()),
                    Value::Integer(row.size),
                    Value::Integer(row.mtime_ns),
                    Value::Text(row.hash.clone()),
                    Value::Real(now),
                ])?;
                stmt.step()?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                db.exec("COMMIT")?;
                Ok(())
            }
            Err(err) => {
                let _ = db.exec("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn get_file(&self, folder_id: &str, relpath: &str) -> Result<Option<FileRecord>> {
        let db = self.lock();
        let mut stmt =
            db.prepare("SELECT relpath, size, mtime_ns, hash FROM files WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        if stmt.step()? {
            Ok(Some(FileRecord {
                relpath: stmt.column_string(0),
                size: stmt.column_i64(1),
                mtime_ns: stmt.column_i64(2),
                hash: stmt.column_string(3),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn delete_file(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM files WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn list_files(&self, folder_id: &str) -> Result<HashMap<String, FileRecord>> {
        let db = self.lock();
        let mut stmt =
            db.prepare("SELECT relpath, size, mtime_ns, hash FROM files WHERE folder_id=?")?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        let mut out = HashMap::new();
        while stmt.step()? {
            let relpath = stmt.column_string(0);
            out.insert(
                relpath.clone(),
                FileRecord {
                    relpath,
                    size: stmt.column_i64(1),
                    mtime_ns: stmt.column_i64(2),
                    hash: stmt.column_string(3),
                },
            );
        }
        Ok(out)
    }

    pub fn forget_folder(&self, folder_id: &str) -> Result<()> {
        let db = self.lock();
        for table in ["files", "tombstones", "conflicts", "history", "base"] {
            let mut stmt = db.prepare(&format!("DELETE FROM {table} WHERE folder_id=?"))?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            stmt.step()?;
        }
        let mut stmt = db.prepare("DELETE FROM meta WHERE key=?")?;
        stmt.bind_all(&[Value::Text(format!("last_sync:{folder_id}"))])?;
        stmt.step()?;
        Ok(())
    }

    // ------------------------------------------------------------------ 墓碑
    pub fn add_tombstone(
        &self,
        folder_id: &str,
        relpath: &str,
        last_hash: &str,
        deleted_at_ns: Option<i64>,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO tombstones(folder_id, relpath, deleted_at_ns, last_hash)
             VALUES(?,?,?,?)
             ON CONFLICT(folder_id, relpath) DO UPDATE SET
               deleted_at_ns=excluded.deleted_at_ns, last_hash=excluded.last_hash",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(deleted_at_ns.unwrap_or_else(now_ns)),
            Value::Text(last_hash.to_string()),
        ])?;
        stmt.step()?;
        drop(stmt);
        let mut stmt = db.prepare("DELETE FROM files WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn remove_tombstone(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM tombstones WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn list_tombstones(&self, folder_id: &str) -> Result<HashMap<String, Tombstone>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT relpath, deleted_at_ns, last_hash FROM tombstones WHERE folder_id=?",
        )?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        let mut out = HashMap::new();
        while stmt.step()? {
            let relpath = stmt.column_string(0);
            out.insert(
                relpath.clone(),
                Tombstone {
                    relpath,
                    deleted_at_ns: stmt.column_i64(1),
                    last_hash: stmt.column_string(2),
                },
            );
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ 同步基线
    /// 取本机与指定对端的基线；旧版共享基线（peer_id=''）兜底合并。
    pub fn get_base_map(&self, folder_id: &str, peer_id: &str) -> Result<BTreeMap<String, String>> {
        let db = self.lock();
        let mut out = BTreeMap::new();
        {
            let mut stmt =
                db.prepare("SELECT relpath, hash FROM base WHERE folder_id=? AND peer_id=''")?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            while stmt.step()? {
                out.insert(stmt.column_string(0), stmt.column_string(1));
            }
        }
        if !peer_id.is_empty() {
            let mut stmt =
                db.prepare("SELECT relpath, hash FROM base WHERE folder_id=? AND peer_id=?")?;
            stmt.bind_all(&[
                Value::Text(folder_id.to_string()),
                Value::Text(peer_id.to_string()),
            ])?;
            while stmt.step()? {
                out.insert(stmt.column_string(0), stmt.column_string(1));
            }
        }
        Ok(out)
    }

    pub fn set_base(&self, folder_id: &str, relpath: &str, hash: &str, peer_id: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO base(folder_id, peer_id, relpath, hash) VALUES(?,?,?,?)
             ON CONFLICT(folder_id, peer_id, relpath) DO UPDATE SET hash=excluded.hash",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(peer_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Text(hash.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn set_base_map(
        &self,
        folder_id: &str,
        mapping: &BTreeMap<String, String>,
        peer_id: &str,
    ) -> Result<()> {
        if mapping.is_empty() {
            return Ok(());
        }
        let db = self.lock();
        db.exec("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let mut stmt = db.prepare(
                "INSERT INTO base(folder_id, peer_id, relpath, hash) VALUES(?,?,?,?)
                 ON CONFLICT(folder_id, peer_id, relpath) DO UPDATE SET hash=excluded.hash",
            )?;
            for (rel, hash) in mapping {
                stmt.reset()?;
                stmt.bind_all(&[
                    Value::Text(folder_id.to_string()),
                    Value::Text(peer_id.to_string()),
                    Value::Text(rel.clone()),
                    Value::Text(hash.clone()),
                ])?;
                stmt.step()?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                db.exec("COMMIT")?;
                Ok(())
            }
            Err(err) => {
                let _ = db.exec("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn remove_base(&self, folder_id: &str, relpath: &str, peer_id: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt =
            db.prepare("DELETE FROM base WHERE folder_id=? AND peer_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(peer_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn purge_tombstones(&self, days: i64) -> Result<i64> {
        let cutoff = now_ns() - (days.max(1) as i128 * 86_400 * 1_000_000_000) as i64;
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM tombstones WHERE deleted_at_ns < ?")?;
        stmt.bind_all(&[Value::Integer(cutoff)])?;
        stmt.step()?;
        Ok(db.changes())
    }

    // ------------------------------------------------------------------ 对端
    pub fn upsert_peer(
        &self,
        device_id: &str,
        name: &str,
        address: &str,
        trusted: Option<bool>,
    ) -> Result<()> {
        let db = self.lock();
        let now = crate::util::now_secs();
        match trusted {
            None => {
                let mut stmt = db.prepare(
                    "INSERT INTO peers(device_id, name, address, last_seen, trusted)
                     VALUES(?,?,?,?,1)
                     ON CONFLICT(device_id) DO UPDATE SET
                       name=COALESCE(NULLIF(excluded.name,''), peers.name),
                       address=excluded.address, last_seen=excluded.last_seen",
                )?;
                stmt.bind_all(&[
                    Value::Text(device_id.to_string()),
                    Value::Text(name.to_string()),
                    Value::Text(address.to_string()),
                    Value::Real(now),
                ])?;
                stmt.step()?;
            }
            Some(flag) => {
                let mut stmt = db.prepare(
                    "INSERT INTO peers(device_id, name, address, last_seen, trusted)
                     VALUES(?,?,?,?,?)
                     ON CONFLICT(device_id) DO UPDATE SET
                       name=COALESCE(NULLIF(excluded.name,''), peers.name),
                       address=excluded.address, last_seen=excluded.last_seen,
                       trusted=excluded.trusted",
                )?;
                stmt.bind_all(&[
                    Value::Text(device_id.to_string()),
                    Value::Text(name.to_string()),
                    Value::Text(address.to_string()),
                    Value::Real(now),
                    Value::Integer(if flag { 1 } else { 0 }),
                ])?;
                stmt.step()?;
            }
        }
        Ok(())
    }

    pub fn get_peer(&self, device_id: &str) -> Result<Option<Peer>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT device_id, name, address, last_seen, trusted FROM peers WHERE device_id=?",
        )?;
        stmt.bind_all(&[Value::Text(device_id.to_string())])?;
        if stmt.step()? {
            Ok(Some(Peer {
                device_id: stmt.column_string(0),
                name: stmt.column_string(1),
                address: stmt.column_string(2),
                last_seen: stmt.column_f64(3),
                trusted: stmt.column_i64(4),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_peers(&self) -> Result<Vec<Peer>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT device_id, name, address, last_seen, trusted FROM peers ORDER BY name",
        )?;
        let mut out = Vec::new();
        while stmt.step()? {
            out.push(Peer {
                device_id: stmt.column_string(0),
                name: stmt.column_string(1),
                address: stmt.column_string(2),
                last_seen: stmt.column_f64(3),
                trusted: stmt.column_i64(4),
            });
        }
        Ok(out)
    }

    pub fn set_peer_trusted(&self, device_id: &str, trusted: bool) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("UPDATE peers SET trusted=? WHERE device_id=?")?;
        stmt.bind_all(&[
            Value::Integer(if trusted { 1 } else { 0 }),
            Value::Text(device_id.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    // ------------------------------------------------------------------ 冲突
    pub fn add_conflict(
        &self,
        folder_id: &str,
        relpath: &str,
        conflict_path: &str,
        peer_device: &str,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO conflicts(folder_id, relpath, conflict_path, peer_device, created_at)
             VALUES(?,?,?,?,?)",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Text(conflict_path.to_string()),
            Value::Text(peer_device.to_string()),
            Value::Real(crate::util::now_secs()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn count_conflicts(&self, folder_id: &str) -> Result<i64> {
        let db = self.lock();
        let mut stmt = db.prepare("SELECT COUNT(*) FROM conflicts WHERE folder_id=?")?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        if stmt.step()? {
            Ok(stmt.column_i64(0))
        } else {
            Ok(0)
        }
    }

    pub fn remove_conflict(&self, conflict_id: i64) -> Result<bool> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM conflicts WHERE id=?")?;
        stmt.bind_all(&[Value::Integer(conflict_id)])?;
        stmt.step()?;
        Ok(true)
    }

    pub fn remove_conflicts_by_paths(
        &self,
        folder_id: &str,
        paths: &[String],
    ) -> Result<i64> {
        if paths.is_empty() {
            return Ok(0);
        }
        let db = self.lock();
        let marks = std::iter::repeat("?")
            .take(paths.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = db.prepare(&format!(
            "DELETE FROM conflicts WHERE folder_id=? AND conflict_path IN ({marks})"
        ))?;
        let mut values = vec![Value::Text(folder_id.to_string())];
        values.extend(paths.iter().cloned().map(Value::Text));
        stmt.bind_all(&values)?;
        stmt.step()?;
        Ok(db.changes())
    }

    pub fn list_conflicts(
        &self,
        folder_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Conflict>> {
        let db = self.lock();
        let sql = if folder_id.is_some() {
            "SELECT id, folder_id, relpath, conflict_path, peer_device, created_at
             FROM conflicts WHERE folder_id=? ORDER BY id DESC LIMIT ?"
        } else {
            "SELECT id, folder_id, relpath, conflict_path, peer_device, created_at
             FROM conflicts ORDER BY id DESC LIMIT ?"
        };
        let mut stmt = db.prepare(sql)?;
        match folder_id {
            Some(id) => stmt.bind_all(&[Value::Text(id.to_string()), Value::Integer(limit)])?,
            None => stmt.bind_all(&[Value::Integer(limit)])?,
        }
        let mut out = Vec::new();
        while stmt.step()? {
            out.push(Conflict {
                id: stmt.column_i64(0),
                folder_id: stmt.column_string(1),
                relpath: stmt.column_string(2),
                conflict_path: stmt.column_string(3),
                peer_device: stmt.column_string(4),
                created_at: stmt.column_f64(5),
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ 历史
    pub fn add_history(
        &self,
        folder_id: &str,
        relpath: &str,
        direction: &str,
        status: &str,
        size: i64,
        detail: &str,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO history(ts, folder_id, relpath, direction, status, size, detail)
             VALUES(?,?,?,?,?,?,?)",
        )?;
        stmt.bind_all(&[
            Value::Real(crate::util::now_secs()),
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Text(direction.to_string()),
            Value::Text(status.to_string()),
            Value::Integer(size),
            Value::Text(detail.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn recent_history(&self, limit: i64) -> Result<Vec<HistoryRecord>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT id, ts, folder_id, relpath, direction, status, size, detail
             FROM history ORDER BY id DESC LIMIT ?",
        )?;
        stmt.bind_all(&[Value::Integer(limit)])?;
        let mut out = Vec::new();
        while stmt.step()? {
            out.push(HistoryRecord {
                id: stmt.column_i64(0),
                ts: stmt.column_f64(1),
                folder_id: stmt.column_string(2),
                relpath: stmt.column_string(3),
                direction: stmt.column_string(4),
                status: stmt.column_string(5),
                size: stmt.column_i64(6),
                detail: stmt.column_string(7),
            });
        }
        Ok(out)
    }

    pub fn trim_history(&self, keep: i64) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "DELETE FROM history WHERE id NOT IN
             (SELECT id FROM history ORDER BY id DESC LIMIT ?)",
        )?;
        stmt.bind_all(&[Value::Integer(keep)])?;
        stmt.step()?;
        Ok(())
    }

    // ------------------------------------------------------------------ 元数据
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO meta(key, value) VALUES(?,?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        )?;
        stmt.bind_all(&[
            Value::Text(key.to_string()),
            Value::Text(value.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let db = self.lock();
        let mut stmt = db.prepare("SELECT value FROM meta WHERE key=?")?;
        stmt.bind_all(&[Value::Text(key.to_string())])?;
        if stmt.step()? {
            Ok(stmt.column_text(0))
        } else {
            Ok(None)
        }
    }

    pub fn set_last_sync(&self, folder_id: &str, ts: Option<f64>) -> Result<()> {
        self.set_meta(
            &format!("last_sync:{folder_id}"),
            &(ts.unwrap_or_else(crate::util::now_secs)).to_string(),
        )
    }

    pub fn get_last_sync(&self, folder_id: &str) -> Result<f64> {
        Ok(self
            .get_meta(&format!("last_sync:{folder_id}"))?
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0))
    }
}

// 便于上层把查询结果直接变成 JSON。
pub fn rows_to_json<T: Serialize>(rows: &[T]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap_or(serde_json::Value::Array(Vec::new()))
}

#[allow(dead_code)]
fn _assert_stmt_send(_: &Stmt<'_>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (PathBuf, Store) {
        let dir = crate::testutil::test_dir(name);
        let store = Store::open(&dir.join("state.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn hash_cache_requires_exact_size_and_mtime() {
        let (dir, store) = temp_store("store-cache");
        store.upsert_file("f", "a.txt", 3, 100, "h1").unwrap();
        assert_eq!(
            store.get_cached_hash("f", "a.txt", 3, 100).unwrap(),
            Some("h1".to_string())
        );
        assert_eq!(store.get_cached_hash("f", "a.txt", 4, 100).unwrap(), None);
        assert_eq!(store.get_cached_hash("f", "a.txt", 3, 101).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tombstone_removes_file_row() {
        let (dir, store) = temp_store("store-tomb");
        store.upsert_file("f", "a.txt", 3, 100, "h1").unwrap();
        store.add_tombstone("f", "a.txt", "h1", None).unwrap();
        assert!(store.get_file("f", "a.txt").unwrap().is_none());
        assert_eq!(
            store.list_tombstones("f").unwrap().get("a.txt").unwrap().last_hash,
            "h1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_is_isolated_per_peer() {
        let (dir, store) = temp_store("store-base");
        store.set_base("f", "a.txt", "h1", "peer-b").unwrap();
        store.set_base("f", "a.txt", "h2", "peer-c").unwrap();
        let b = store.get_base_map("f", "peer-b").unwrap();
        let c = store.get_base_map("f", "peer-c").unwrap();
        assert_eq!(b.get("a.txt").unwrap(), "h1");
        assert_eq!(c.get("a.txt").unwrap(), "h2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_base_migration_backs_up_and_uses_empty_peer() {
        let dir = crate::testutil::test_dir("store-migrate");
        let db_path = dir.join("state.db");
        {
            let db = Db::open(&db_path).unwrap();
            db.exec("CREATE TABLE base (folder_id TEXT NOT NULL, relpath TEXT NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (folder_id, relpath));")
                .unwrap();
            db.exec("INSERT INTO base VALUES('f','a.txt','old-hash');")
                .unwrap();
        }
        let store = Store::open(&db_path).unwrap();
        let base = store.get_base_map("f", "").unwrap();
        assert_eq!(base.get("a.txt").unwrap(), "old-hash");
        let has_backup = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("state.db.bak-v2-")
        });
        assert!(has_backup);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tombstone_purge_respects_days() {
        let (dir, store) = temp_store("store-purge");
        let old = now_ns() - 40 * 86_400 * 1_000_000_000;
        store
            .add_tombstone("f", "old.txt", "h", Some(old))
            .unwrap();
        store.add_tombstone("f", "new.txt", "h", None).unwrap();
        let removed = store.purge_tombstones(30).unwrap();
        assert_eq!(removed, 1);
        let left = store.list_tombstones("f").unwrap();
        assert!(!left.contains_key("old.txt"));
        assert!(left.contains_key("new.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bulk_upsert_and_conflict_count() {
        let (dir, store) = temp_store("store-bulk");
        let rows = vec![
            FileRecord { relpath: "a".into(), size: 1, mtime_ns: 1, hash: "h1".into() },
            FileRecord { relpath: "b".into(), size: 2, mtime_ns: 2, hash: "h2".into() },
        ];
        store.upsert_files("f", &rows).unwrap();
        assert_eq!(store.list_files("f").unwrap().len(), 2);
        store.add_conflict("f", "a", "a (冲突副本 PC).txt", "peer").unwrap();
        store.add_conflict("f", "b", "b (冲突副本 PC).txt", "peer").unwrap();
        assert_eq!(store.count_conflicts("f").unwrap(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_is_trimmed() {
        let (dir, store) = temp_store("store-history");
        for i in 0..5 {
            store
                .add_history("f", &format!("p{i}"), "up", "done", 1, "")
                .unwrap();
        }
        store.trim_history(2).unwrap();
        assert_eq!(store.recent_history(10).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_roundtrip() {
        let (dir, store) = temp_store("store-meta");
        store.set_last_sync("f", Some(12.5)).unwrap();
        assert_eq!(store.get_last_sync("f").unwrap(), 12.5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflict_resolve_only_removes_record() {
        let (dir, store) = temp_store("store-conflict-resolve");
        store
            .add_conflict("f", "a.txt", "a (冲突副本 PC).txt", "peer")
            .unwrap();
        let rows = store.list_conflicts(Some("f"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(store.count_conflicts("f").unwrap(), 1);
        store.remove_conflict(rows[0].id).unwrap();
        assert_eq!(store.count_conflicts("f").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}