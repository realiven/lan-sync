//! SQLite 台账：文件/墓碑/每对端基线/对端/冲突/历史/meta。
//!
//! 表结构沿用既有 `state.db` 格式，可直接接管。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    size          INTEGER NOT NULL DEFAULT -1,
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
    trusted   INTEGER NOT NULL DEFAULT 1,
    sync_port INTEGER NOT NULL DEFAULT 0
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

-- 目录台账（协议 v2）。dirs 记录本机最近一次扫描到的目录，用于识别
-- “连续两轮缺失”的目录删除；dir_tombstones 记录已确认的目录删除，
-- 防止对端把已删空目录重新推回来。
CREATE TABLE IF NOT EXISTS dirs (
    folder_id  TEXT NOT NULL,
    relpath    TEXT NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);

CREATE TABLE IF NOT EXISTS dir_tombstones (
    folder_id     TEXT NOT NULL,
    relpath       TEXT NOT NULL,
    deleted_at_ns INTEGER NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);

-- 复活记录：用户从回收区恢复、或本地重新出现的文件，在短时间内优先于
-- 对端的删除请求，避免“刚恢复就被对端按旧墓碑再删一次”。
CREATE TABLE IF NOT EXISTS revived (
    folder_id     TEXT NOT NULL,
    relpath       TEXT NOT NULL,
    revived_at_ns INTEGER NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);

-- 推送抑制：对端在 push_open 阶段按自己的忽略/超限规则拒绝接收的路径。
-- 两端规则不对称时重试也不会成功；本地内容 hash 未变且未过重试间隔前不再推送。
CREATE TABLE IF NOT EXISTS push_skips (
    folder_id  TEXT NOT NULL,
    relpath    TEXT NOT NULL,
    hash       TEXT NOT NULL,
    reason     TEXT NOT NULL DEFAULT '',
    skipped_at REAL NOT NULL,
    PRIMARY KEY (folder_id, relpath)
);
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
    /// 删除前最后已知文件大小；旧库历史墓碑未知时为 -1。不进入线上 3 元素墓碑协议格式。
    pub size: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Peer {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub last_seen: f64,
    pub trusted: i64,
    /// 对端上次握手/发现时通告的同步端口；0 表示旧版台账没有记录。
    pub sync_port: i64,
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

pub const BUCKET_COUNT: usize = 16;

/// 路径分桶：对相对路径做 BLAKE2b 后取首字节低 4 位。
/// 两端对同一路径必然算出同一个桶号，用于 v5 分桶摘要。
pub fn bucket_of(relpath: &str) -> String {
    let hash = crate::hashing::hash_bytes(relpath.as_bytes());
    // hash_bytes 返回十六进制字符串，必须先把前两个字符解析成字节再取低 4 位。
    let first = u8::from_str_radix(hash.get(..2).unwrap_or("00"), 16).unwrap_or(0);
    format!("{:x}", first & 0x0f)
}

/// 提交事务；COMMIT 本身失败时也回滚，避免把连接留在未结束事务里。
fn commit_or_rollback(db: &Db, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => match db.exec("COMMIT") {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = db.exec("ROLLBACK");
                Err(err)
            }
        },
        Err(err) => {
            let _ = db.exec("ROLLBACK");
            Err(err)
        }
    }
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
        store.migrate_peer_sync_port()?;
        store.migrate_tombstone_size()?;
        store.migrate_base_per_peer()?;
        Ok(store)
    }

    /// 旧版 peers 表没有 sync_port 列：补列后重启才能记住非默认端口的对端。
    fn migrate_peer_sync_port(&self) -> Result<()> {
        let db = self.db.lock().unwrap();
        let columns = {
            let mut stmt = db.prepare("PRAGMA table_info(peers)")?;
            let mut names = Vec::new();
            while stmt.step()? {
                names.push(stmt.column_string(1));
            }
            names
        };
        if !columns.iter().any(|name| name == "sync_port") {
            db.exec("ALTER TABLE peers ADD COLUMN sync_port INTEGER NOT NULL DEFAULT 0")?;
        }
        Ok(())
    }

    /// 墓碑记录删除前文件大小（旧库历史墓碑为 -1 表示未知），供 P0-23 超限墓碑过滤。
    fn migrate_tombstone_size(&self) -> Result<()> {
        let db = self.db.lock().unwrap();
        let columns = {
            let mut stmt = db.prepare("PRAGMA table_info(tombstones)")?;
            let mut names = Vec::new();
            while stmt.step()? {
                names.push(stmt.column_string(1));
            }
            names
        };
        if !columns.iter().any(|name| name == "size") {
            db.exec("ALTER TABLE tombstones ADD COLUMN size INTEGER NOT NULL DEFAULT -1")?;
        }
        Ok(())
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
        commit_or_rollback(&db, migration)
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
        commit_or_rollback(&db, result)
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
        db.exec("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            for table in [
                "files",
                "tombstones",
                "conflicts",
                "history",
                "base",
                "dirs",
                "dir_tombstones",
                "revived",
                "push_skips",
            ] {
                let mut stmt = db.prepare(&format!("DELETE FROM {table} WHERE folder_id=?"))?;
                stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
                stmt.step()?;
            }
            let mut stmt = db.prepare("DELETE FROM meta WHERE key=?")?;
            stmt.bind_all(&[Value::Text(format!("last_sync:{folder_id}"))])?;
            stmt.step()?;
            Ok(())
        })();
        commit_or_rollback(&db, result)
    }

    // ------------------------------------------------------------------ 目录台账
    pub fn list_dirs(&self, folder_id: &str) -> Result<HashSet<String>> {
        let db = self.lock();
        let mut stmt = db.prepare("SELECT relpath FROM dirs WHERE folder_id=?")?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        let mut out = HashSet::new();
        while stmt.step()? {
            out.insert(stmt.column_string(0));
        }
        Ok(out)
    }

    /// 记录本轮扫描到的目录（只增改，不删除缺失项——缺失要等两轮确认后
    /// 由 `delete_dir` 移除，否则“两次扫描才落墓碑”的规则会失效）。
    pub fn upsert_dirs(&self, folder_id: &str, dirs: &BTreeSet<String>) -> Result<()> {
        if dirs.is_empty() {
            return Ok(());
        }
        let db = self.lock();
        db.exec("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let now = crate::util::now_secs();
            let mut ins = db.prepare(
                "INSERT INTO dirs(folder_id, relpath, updated_at) VALUES(?,?,?)
                 ON CONFLICT(folder_id, relpath) DO UPDATE SET updated_at=excluded.updated_at",
            )?;
            for dir in dirs {
                ins.reset()?;
                ins.bind_all(&[
                    Value::Text(folder_id.to_string()),
                    Value::Text(dir.clone()),
                    Value::Real(now),
                ])?;
                ins.step()?;
            }
            Ok(())
        })();
        commit_or_rollback(&db, result)
    }

    pub fn delete_dir(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM dirs WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn add_dir_tombstone(
        &self,
        folder_id: &str,
        relpath: &str,
        deleted_at_ns: Option<i64>,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO dir_tombstones(folder_id, relpath, deleted_at_ns) VALUES(?,?,?)
             ON CONFLICT(folder_id, relpath) DO UPDATE SET deleted_at_ns=excluded.deleted_at_ns",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(deleted_at_ns.unwrap_or_else(now_ns)),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn remove_dir_tombstone(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt =
            db.prepare("DELETE FROM dir_tombstones WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn list_dir_tombstones(&self, folder_id: &str) -> Result<HashMap<String, i64>> {
        let db = self.lock();
        let mut stmt =
            db.prepare("SELECT relpath, deleted_at_ns FROM dir_tombstones WHERE folder_id=?")?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        let mut out = HashMap::new();
        while stmt.step()? {
            out.insert(stmt.column_string(0), stmt.column_i64(1));
        }
        Ok(out)
    }

    pub fn purge_dir_tombstones(&self, days: i64) -> Result<i64> {
        let cutoff = now_ns() - (days.max(1) as i128 * 86_400 * 1_000_000_000) as i64;
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM dir_tombstones WHERE deleted_at_ns < ?")?;
        stmt.bind_all(&[Value::Integer(cutoff)])?;
        stmt.step()?;
        Ok(db.changes())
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
        // 写墓碑与删 files 行必须原子：否则崩溃可能留下“墓碑 + 文件行并存”，
        // 让后续同步误判该文件仍在磁盘而被复活，或造成状态不一致。
        db.exec("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            // 在删 files 台账行之前同事务从 files 带出删除前 size；台账无该文件时记 -1（未知）。
            let mut stmt = db.prepare(
                "INSERT INTO tombstones(folder_id, relpath, deleted_at_ns, last_hash, size)
                 VALUES(?,?,?, ?, COALESCE((SELECT size FROM files WHERE folder_id=? AND relpath=?), -1))
                 ON CONFLICT(folder_id, relpath) DO UPDATE SET
                   deleted_at_ns=excluded.deleted_at_ns, last_hash=excluded.last_hash, size=excluded.size",
            )?;
            stmt.bind_all(&[
                Value::Text(folder_id.to_string()),
                Value::Text(relpath.to_string()),
                Value::Integer(deleted_at_ns.unwrap_or_else(now_ns)),
                Value::Text(last_hash.to_string()),
                Value::Text(folder_id.to_string()),
                Value::Text(relpath.to_string()),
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
        })();
        commit_or_rollback(&db, result)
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

    /// 文件夹状态摘要：文件台账 + 墓碑 + 目录存在性。
///
/// 握手时双方交换摘要，相同就跳过整轮清单交换；只在对端确实有变化时
/// 才做全量对账。摘要只读数据库，成本 O(行数)，60 秒一次的空闲兜底可接受。
pub fn folder_digest(&self, folder_id: &str) -> Result<String> {
        use blake2::digest::Update;
        use blake2::Digest as _;
        let db = self.lock();
        let mut hasher = crate::hashing::new_hasher();
        fn feed_i64(hasher: &mut crate::hashing::Hasher, value: i64) {
            Update::update(hasher, &value.to_le_bytes());
        }
        {
            let mut stmt = db.prepare(
                "SELECT relpath, size, mtime_ns, hash FROM files
                 WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            Update::update(&mut hasher, b"F");
            while stmt.step()? {
                Update::update(&mut hasher, stmt.column_string(0).as_bytes());
                feed_i64(&mut hasher, stmt.column_i64(1));
                feed_i64(&mut hasher, stmt.column_i64(2));
                Update::update(&mut hasher, stmt.column_string(3).as_bytes());
                Update::update(&mut hasher, b"\0");
            }
        }
        {
            // 摘要不含墓碑时间戳：同一文件的删除在两端各自落墓碑的时刻必然不同，
            // 把 deleted_at_ns 算进摘要会让双方摘要永远不一致，删除一次之后
            // 摘要快速路径就永久失效（每次握手都要全量核对清单）。
            let mut stmt = db.prepare(
                "SELECT relpath, last_hash FROM tombstones
                 WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            Update::update(&mut hasher, b"T");
            while stmt.step()? {
                Update::update(&mut hasher, stmt.column_string(0).as_bytes());
                Update::update(&mut hasher, stmt.column_string(1).as_bytes());
                Update::update(&mut hasher, b"\0");
            }
        }
        {
            let mut stmt =
                db.prepare("SELECT relpath FROM dirs WHERE folder_id=? ORDER BY relpath")?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            Update::update(&mut hasher, b"D");
            while stmt.step()? {
                Update::update(&mut hasher, stmt.column_string(0).as_bytes());
                Update::update(&mut hasher, b"\0");
            }
        }
        {
            let mut stmt = db.prepare(
                "SELECT relpath FROM dir_tombstones WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            Update::update(&mut hasher, b"X");
            while stmt.step()? {
                Update::update(&mut hasher, stmt.column_string(0).as_bytes());
                Update::update(&mut hasher, b"\0");
            }
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// v5 分桶摘要：路径按哈希分到 16 个桶，每桶独立计算与
    /// `folder_digest` 同构的状态摘要（文件台账 + 墓碑 + 目录）。
    /// 握手对比后只拉取摘要变化的桶，避免大目录整份清单重传。
    pub fn folder_bucket_digests(&self, folder_id: &str) -> Result<HashMap<String, String>> {
        use blake2::digest::Update;
        use blake2::Digest as _;
        fn feed_i64(hasher: &mut crate::hashing::Hasher, value: i64) {
            Update::update(hasher, &value.to_le_bytes());
        }
        let db = self.lock();
        let ids: Vec<String> = (0..BUCKET_COUNT).map(|i| format!("{i:x}")).collect();
        let mut hashers: HashMap<String, crate::hashing::Hasher> = ids
            .iter()
            .map(|bucket| (bucket.clone(), crate::hashing::new_hasher()))
            .collect();
        macro_rules! marker {
            ($byte:expr) => {
                for hasher in hashers.values_mut() {
                    Update::update(hasher, $byte);
                }
            };
        }
        marker!(b"F");
        {
            let mut stmt = db.prepare(
                "SELECT relpath, size, mtime_ns, hash FROM files
                 WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            while stmt.step()? {
                let rel = stmt.column_string(0);
                let hasher = hashers.get_mut(&bucket_of(&rel)).unwrap();
                Update::update(hasher, rel.as_bytes());
                feed_i64(hasher, stmt.column_i64(1));
                feed_i64(hasher, stmt.column_i64(2));
                Update::update(hasher, stmt.column_string(3).as_bytes());
                Update::update(hasher, b"\0");
            }
        }
        marker!(b"T");
        {
            // 同 folder_digest：墓碑时间戳两端不一致，不能进入分桶摘要。
            let mut stmt = db.prepare(
                "SELECT relpath, last_hash FROM tombstones
                 WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            while stmt.step()? {
                let rel = stmt.column_string(0);
                let hasher = hashers.get_mut(&bucket_of(&rel)).unwrap();
                Update::update(hasher, rel.as_bytes());
                Update::update(hasher, stmt.column_string(1).as_bytes());
                Update::update(hasher, b"\0");
            }
        }
        marker!(b"D");
        {
            let mut stmt =
                db.prepare("SELECT relpath FROM dirs WHERE folder_id=? ORDER BY relpath")?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            while stmt.step()? {
                let rel = stmt.column_string(0);
                let hasher = hashers.get_mut(&bucket_of(&rel)).unwrap();
                Update::update(hasher, rel.as_bytes());
                Update::update(hasher, b"\0");
            }
        }
        marker!(b"X");
        {
            let mut stmt = db.prepare(
                "SELECT relpath FROM dir_tombstones WHERE folder_id=? ORDER BY relpath",
            )?;
            stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
            while stmt.step()? {
                let rel = stmt.column_string(0);
                let hasher = hashers.get_mut(&bucket_of(&rel)).unwrap();
                Update::update(hasher, rel.as_bytes());
                Update::update(hasher, b"\0");
            }
        }
        Ok(ids
            .into_iter()
            .map(|bucket| {
                let hasher = hashers.remove(&bucket).unwrap();
                (bucket, hex::encode(hasher.finalize()))
            })
            .collect())
    }

    pub fn get_tombstone(&self, folder_id: &str, relpath: &str) -> Result<Option<Tombstone>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT relpath, deleted_at_ns, last_hash, size FROM tombstones
             WHERE folder_id=? AND relpath=?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        if stmt.step()? {
            Ok(Some(Tombstone {
                relpath: stmt.column_string(0),
                deleted_at_ns: stmt.column_i64(1),
                last_hash: stmt.column_string(2),
                size: stmt.column_i64(3),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_tombstones(&self, folder_id: &str) -> Result<HashMap<String, Tombstone>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT relpath, deleted_at_ns, last_hash, size FROM tombstones WHERE folder_id=?",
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
                    size: stmt.column_i64(3),
                },
            );
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ 同步基线
    /// 取本机与指定对端的基线；共享基线（peer_id=''）兜底合并。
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
        commit_or_rollback(&db, result)
    }

    pub fn purge_tombstones(&self, days: i64) -> Result<i64> {
        let cutoff = now_ns() - (days.max(1) as i128 * 86_400 * 1_000_000_000) as i64;
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM tombstones WHERE deleted_at_ns < ?")?;
        stmt.bind_all(&[Value::Integer(cutoff)])?;
        stmt.step()?;
        Ok(db.changes())
    }

    // ------------------------------------------------------------------ 复活保护
    /// 记录一次“文件复活”（用户从回收区恢复，或推送撤回了一个已删文件）。
    /// 在保护窗口内，对端基于旧墓碑发来的删除请求会被拒绝。
    pub fn mark_revived(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO revived(folder_id, relpath, revived_at_ns) VALUES(?,?,?)
             ON CONFLICT(folder_id, relpath) DO UPDATE SET revived_at_ns=excluded.revived_at_ns",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(now_ns()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn is_revived(&self, folder_id: &str, relpath: &str, window_ns: i64) -> Result<bool> {
        let cutoff = now_ns() - window_ns.max(0);
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT 1 FROM revived WHERE folder_id=? AND relpath=? AND revived_at_ns >= ?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Integer(cutoff),
        ])?;
        stmt.step()
    }

    pub fn revived_at(&self, folder_id: &str, relpath: &str) -> Result<Option<i64>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT revived_at_ns FROM revived WHERE folder_id=? AND relpath=?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        if stmt.step()? {
            Ok(Some(stmt.column_i64(0)))
        } else {
            Ok(None)
        }
    }

    pub fn list_revived(&self, folder_id: &str, window_ns: i64) -> Result<HashSet<String>> {
        let cutoff = now_ns() - window_ns.max(0);
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT relpath FROM revived WHERE folder_id=? AND revived_at_ns >= ?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Integer(cutoff),
        ])?;
        let mut out = HashSet::new();
        while stmt.step()? {
            out.insert(stmt.column_string(0));
        }
        Ok(out)
    }

    pub fn clear_revived(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM revived WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    pub fn purge_revived(&self, days: i64) -> Result<i64> {
        let cutoff = now_ns() - (days.max(1) as i128 * 86_400 * 1_000_000_000) as i64;
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM revived WHERE revived_at_ns < ?")?;
        stmt.bind_all(&[Value::Integer(cutoff)])?;
        stmt.step()?;
        Ok(db.changes())
    }

    // ------------------------------------------------------------------ 推送抑制
    /// 记录“对端拒绝接收该路径（忽略/超限规则不对称）”。本地 hash 未变且未到
    /// 重试间隔前不再重复推送，避免 5 秒一轮的推送/拒绝死循环与 WARNING 刷屏。
    pub fn add_push_skip(
        &self,
        folder_id: &str,
        relpath: &str,
        hash: &str,
        reason: &str,
    ) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "INSERT INTO push_skips(folder_id, relpath, hash, reason, skipped_at) VALUES(?,?,?,?,?)
             ON CONFLICT(folder_id, relpath) DO UPDATE SET
               hash=excluded.hash, reason=excluded.reason, skipped_at=excluded.skipped_at",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
            Value::Text(hash.to_string()),
            Value::Text(reason.to_string()),
            Value::Real(crate::util::now_secs()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    /// 读该文件夹被对端拒绝过的路径（relpath → (当时本地 hash, 记录时间秒)）。
    pub fn push_skips(&self, folder_id: &str) -> Result<HashMap<String, (String, f64)>> {
        let db = self.lock();
        let mut stmt =
            db.prepare("SELECT relpath, hash, skipped_at FROM push_skips WHERE folder_id=?")?;
        stmt.bind_all(&[Value::Text(folder_id.to_string())])?;
        let mut out = HashMap::new();
        while stmt.step()? {
            out.insert(
                stmt.column_string(0),
                (stmt.column_string(1), stmt.column_f64(2)),
            );
        }
        Ok(out)
    }

    pub fn clear_push_skip(&self, folder_id: &str, relpath: &str) -> Result<()> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM push_skips WHERE folder_id=? AND relpath=?")?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        stmt.step()?;
        Ok(())
    }

    // ------------------------------------------------------------------ 对端
    pub fn upsert_peer(
        &self,
        device_id: &str,
        name: &str,
        address: &str,
        sync_port: i64,
        trusted: Option<bool>,
    ) -> Result<()> {
        let db = self.lock();
        let now = crate::util::now_secs();
        let port = if (1..=65535).contains(&sync_port) {
            sync_port
        } else {
            0
        };
        match trusted {
            None => {
                let mut stmt = db.prepare(
                    "INSERT INTO peers(device_id, name, address, last_seen, trusted, sync_port)
                     VALUES(?,?,?,?,1,?)
                     ON CONFLICT(device_id) DO UPDATE SET
                       name=COALESCE(NULLIF(excluded.name,''), peers.name),
                       address=excluded.address, last_seen=excluded.last_seen,
                       sync_port=CASE WHEN excluded.sync_port > 0 THEN excluded.sync_port ELSE peers.sync_port END",
                )?;
                stmt.bind_all(&[
                    Value::Text(device_id.to_string()),
                    Value::Text(name.to_string()),
                    Value::Text(address.to_string()),
                    Value::Real(now),
                    Value::Integer(port),
                ])?;
                stmt.step()?;
            }
            Some(flag) => {
                let mut stmt = db.prepare(
                    "INSERT INTO peers(device_id, name, address, last_seen, trusted, sync_port)
                     VALUES(?,?,?,?,?,?)
                     ON CONFLICT(device_id) DO UPDATE SET
                       name=COALESCE(NULLIF(excluded.name,''), peers.name),
                       address=excluded.address, last_seen=excluded.last_seen,
                       trusted=excluded.trusted,
                       sync_port=CASE WHEN excluded.sync_port > 0 THEN excluded.sync_port ELSE peers.sync_port END",
                )?;
                stmt.bind_all(&[
                    Value::Text(device_id.to_string()),
                    Value::Text(name.to_string()),
                    Value::Text(address.to_string()),
                    Value::Real(now),
                    Value::Integer(if flag { 1 } else { 0 }),
                    Value::Integer(port),
                ])?;
                stmt.step()?;
            }
        }
        Ok(())
    }

    pub fn get_peer(&self, device_id: &str) -> Result<Option<Peer>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT device_id, name, address, last_seen, trusted, sync_port FROM peers WHERE device_id=?",
        )?;
        stmt.bind_all(&[Value::Text(device_id.to_string())])?;
        if stmt.step()? {
            Ok(Some(Peer {
                device_id: stmt.column_string(0),
                name: stmt.column_string(1),
                address: stmt.column_string(2),
                last_seen: stmt.column_f64(3),
                trusted: stmt.column_i64(4),
                sync_port: stmt.column_i64(5),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_peers(&self) -> Result<Vec<Peer>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT device_id, name, address, last_seen, trusted, sync_port FROM peers ORDER BY name",
        )?;
        let mut out = Vec::new();
        while stmt.step()? {
            out.push(Peer {
                device_id: stmt.column_string(0),
                name: stmt.column_string(1),
                address: stmt.column_string(2),
                last_seen: stmt.column_f64(3),
                trusted: stmt.column_i64(4),
                sync_port: stmt.column_i64(5),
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
        // 只有真的删到行才算成功：不存在的 id 应返回 false，供上层区分。
        Ok(db.changes() > 0)
    }

    /// 本程序为该原文件登记过的冲突副本路径：清理旧副本时只允许删除这些，
    /// 避免把用户自己命名的、恰好符合「冲突副本」模式的文件误删。
    pub fn conflict_paths(&self, folder_id: &str, relpath: &str) -> Result<Vec<String>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT conflict_path FROM conflicts WHERE folder_id=? AND relpath=?",
        )?;
        stmt.bind_all(&[
            Value::Text(folder_id.to_string()),
            Value::Text(relpath.to_string()),
        ])?;
        let mut out = Vec::new();
        while stmt.step()? {
            out.push(stmt.column_string(0));
        }
        Ok(out)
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
        self.list_conflicts_page(folder_id, limit, 0)
    }

    /// 冲突分页：按 id 倒序（最新在前）跳过 `offset` 条；`folder_id` 为 None 或空串时不筛选。
    pub fn list_conflicts_page(
        &self,
        folder_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Conflict>> {
        let folder_id = folder_id.filter(|s| !s.is_empty());
        let limit = limit.max(1);
        let offset = offset.max(0);
        let db = self.lock();
        let sql = if folder_id.is_some() {
            "SELECT id, folder_id, relpath, conflict_path, peer_device, created_at
             FROM conflicts WHERE folder_id=? ORDER BY id DESC LIMIT ? OFFSET ?"
        } else {
            "SELECT id, folder_id, relpath, conflict_path, peer_device, created_at
             FROM conflicts ORDER BY id DESC LIMIT ? OFFSET ?"
        };
        let mut stmt = db.prepare(sql)?;
        match folder_id {
            Some(id) => stmt.bind_all(&[
                Value::Text(id.to_string()),
                Value::Integer(limit),
                Value::Integer(offset),
            ])?,
            None => stmt.bind_all(&[
                Value::Integer(limit),
                Value::Integer(offset),
            ])?,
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
        self.recent_history_page(limit, 0)
    }

    /// 分页读取同步记录（offset 从最新一条开始跳过），供界面「加载更多」使用。
    pub fn recent_history_page(&self, limit: i64, offset: i64) -> Result<Vec<HistoryRecord>> {
        let db = self.lock();
        let mut stmt = db.prepare(
            "SELECT id, ts, folder_id, relpath, direction, status, size, detail
             FROM history ORDER BY id DESC LIMIT ? OFFSET ?",
        )?;
        stmt.bind_all(&[Value::Integer(limit), Value::Integer(offset.max(0))])?;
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

    pub fn count_history(&self) -> Result<i64> {
        let db = self.lock();
        let mut stmt = db.prepare("SELECT COUNT(*) FROM history")?;
        if stmt.step()? {
            Ok(stmt.column_i64(0))
        } else {
            Ok(0)
        }
    }

    /// 删除对端持久化记录（用户主动移除/解绑设备时使用）。
    pub fn remove_peer(&self, device_id: &str) -> Result<bool> {
        let db = self.lock();
        let mut stmt = db.prepare("DELETE FROM peers WHERE device_id=?")?;
        stmt.bind_all(&[Value::Text(device_id.to_string())])?;
        stmt.step()?;
        Ok(db.changes() > 0)
    }

    /// 全部文件夹的冲突副本总数（不按文件夹筛选）。
    pub fn count_all_conflicts(&self) -> Result<i64> {
        let db = self.lock();
        let mut stmt = db.prepare("SELECT COUNT(*) FROM conflicts")?;
        if stmt.step()? {
            Ok(stmt.column_i64(0))
        } else {
            Ok(0)
        }
    }

    /// 按可选文件夹统计冲突总数（与列表的 `folder_id` 筛选保持一致口径）。
    pub fn count_conflicts_filtered(&self, folder_id: Option<&str>) -> Result<i64> {
        match folder_id.filter(|s| !s.is_empty()) {
            Some(id) => self.count_conflicts(id),
            None => self.count_all_conflicts(),
        }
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

    #[test]
    fn bucket_of_uses_low_nibble_of_first_hash_byte() {
        // 旧实现取的是十六进制字符的低 4 位（只会得到 0-9/a-f 中的一部分），
        // 现在必须先解析首字节再取低 4 位，保证 16 个桶都能出现。
        let mut seen = std::collections::BTreeSet::new();
        for index in 0..256 {
            let bucket = bucket_of(&format!("dir/file-{index}.bin"));
            assert_eq!(bucket.len(), 1);
            assert!(bucket.chars().all(|c| c.is_ascii_hexdigit()));
            let value = u8::from_str_radix(&bucket, 16).unwrap();
            assert!(value < 16);
            // 交叉验证：桶号就是 BLAKE2b 首字节低 4 位。
            let hash = crate::hashing::hash_bytes(format!("dir/file-{index}.bin").as_bytes());
            let first = u8::from_str_radix(&hash[..2], 16).unwrap();
            assert_eq!(value, first & 0x0f);
            seen.insert(bucket);
        }
        assert!(
            seen.len() >= 12,
            "256 个路径应覆盖大多数桶，实际只有 {} 个",
            seen.len()
        );
    }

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
    fn revived_marks_and_expires() {
        let (dir, store) = temp_store("store-revived");
        assert!(!store.is_revived("f", "a.txt", 600_000_000_000).unwrap());
        store.mark_revived("f", "a.txt").unwrap();
        assert!(store.is_revived("f", "a.txt", 600_000_000_000).unwrap());
        store.clear_revived("f", "a.txt").unwrap();
        assert!(!store.is_revived("f", "a.txt", 600_000_000_000).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_digest_changes_with_files_and_tombstones() {
        let (dir, store) = temp_store("store-digest");
        let empty = store.folder_digest("f").unwrap();
        store.upsert_file("f", "a.txt", 3, 100, "h1").unwrap();
        let one = store.folder_digest("f").unwrap();
        assert_ne!(empty, one);
        store.upsert_file("f", "a.txt", 3, 100, "h2").unwrap();
        let changed = store.folder_digest("f").unwrap();
        assert_ne!(one, changed);
        store.add_tombstone("f", "a.txt", "h2", None).unwrap();
        let tomb = store.folder_digest("f").unwrap();
        assert_ne!(changed, tomb);
        assert_eq!(tomb, store.folder_digest("f").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_bucket_digests_change_only_affected_bucket() {
        let (dir, store) = temp_store("store-buckets");
        let before = store.folder_bucket_digests("f").unwrap();
        assert_eq!(before.len(), BUCKET_COUNT);
        let path = "docs/report.bin";
        let bucket = bucket_of(path);
        store.upsert_file("f", path, 3, 100, "h1").unwrap();
        let after = store.folder_bucket_digests("f").unwrap();
        assert_ne!(before.get(&bucket), after.get(&bucket));
        for (id, digest) in &before {
            if *id != bucket {
                assert_eq!(digest, after.get(id).unwrap(), "其他桶不应变化：{id}");
            }
        }
        let before_tomb = after.clone();
        store.add_tombstone("f", path, "h1", None).unwrap();
        let after_tomb = store.folder_bucket_digests("f").unwrap();
        assert_ne!(before_tomb.get(&bucket), after_tomb.get(&bucket));
        // 同桶路径共享一个桶摘要；跨桶路径不互相影响。
        let other = (0..1000)
            .map(|i| format!("f{i}.txt"))
            .find(|p| bucket_of(p) != bucket)
            .unwrap();
        store.upsert_file("f", &other, 1, 1, "h").unwrap();
        let after_other = store.folder_bucket_digests("f").unwrap();
        assert_eq!(after_tomb.get(&bucket), after_other.get(&bucket));
        assert_ne!(after_tomb.get(&bucket_of(&other)), after_other.get(&bucket_of(&other)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revived_list_is_per_folder() {
        let (dir, store) = temp_store("store-revived-list");
        store.mark_revived("f", "a.txt").unwrap();
        let rows = store.list_revived("f", 600_000_000_000).unwrap();
        assert!(rows.contains("a.txt"));
        assert!(!rows.contains("b.txt"));
        assert!(store
            .list_revived("other", 600_000_000_000)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revived_purge_removes_old_rows() {
        let (dir, store) = temp_store("store-revived-purge");
        store.mark_revived("f", "new.txt").unwrap();
        {
            let db = store.lock();
            let mut stmt = db
                .prepare("INSERT INTO revived(folder_id, relpath, revived_at_ns) VALUES('f','old.txt',1)")
                .unwrap();
            stmt.step().unwrap();
        }
        assert_eq!(store.purge_revived(30).unwrap(), 1);
        assert!(store.is_revived("f", "new.txt", 600_000_000_000).unwrap());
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
    fn dirs_ledger_upsert_and_delete() {
        let (dir, store) = temp_store("store-dirs");
        let dirs: BTreeSet<String> = ["a".to_string(), "a/b".to_string()]
            .into_iter()
            .collect();
        store.upsert_dirs("f", &dirs).unwrap();
        let listed = store.list_dirs("f").unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains("a/b"));
        store.delete_dir("f", "a/b").unwrap();
        let listed = store.list_dirs("f").unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed.contains("a/b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_tombstones_add_list_remove_and_purge() {
        let (dir, store) = temp_store("store-dir-tomb");
        let old = now_ns() - 40 * 86_400 * 1_000_000_000;
        store.add_dir_tombstone("f", "old-dir", Some(old)).unwrap();
        store.add_dir_tombstone("f", "new-dir", None).unwrap();
        let tombs = store.list_dir_tombstones("f").unwrap();
        assert_eq!(tombs.len(), 2);
        assert!(tombs.contains_key("old-dir"));

        let removed = store.purge_dir_tombstones(30).unwrap();
        assert_eq!(removed, 1);
        let tombs = store.list_dir_tombstones("f").unwrap();
        assert!(!tombs.contains_key("old-dir"));
        assert!(tombs.contains_key("new-dir"));

        store.remove_dir_tombstone("f", "new-dir").unwrap();
        assert!(store.list_dir_tombstones("f").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_folder_clears_dir_tables() {
        let (dir, store) = temp_store("store-forget-dirs");
        let dirs: BTreeSet<String> = ["x".to_string()].into_iter().collect();
        store.upsert_dirs("f", &dirs).unwrap();
        store.add_dir_tombstone("f", "y", None).unwrap();
        store.forget_folder("f").unwrap();
        assert!(store.list_dirs("f").unwrap().is_empty());
        assert!(store.list_dir_tombstones("f").unwrap().is_empty());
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

    #[test]
    fn conflict_pagination_and_folder_totals_are_consistent() {
        let (dir, store) = temp_store("store-conflict-page");
        for i in 0..125 {
            store
                .add_conflict(
                    "f1",
                    &format!("a{i:03}.txt"),
                    &format!("a{i:03} (冲突副本 P).txt"),
                    "peer",
                )
                .unwrap();
        }
        for i in 0..7 {
            store
                .add_conflict("f2", &format!("b{i}.txt"), &format!("b{i} (冲突副本 P).txt"), "peer")
                .unwrap();
        }
        assert_eq!(store.count_all_conflicts().unwrap(), 132);
        assert_eq!(store.count_conflicts_filtered(None).unwrap(), 132);
        assert_eq!(store.count_conflicts_filtered(Some("")).unwrap(), 132);
        assert_eq!(store.count_conflicts_filtered(Some("f1")).unwrap(), 125);
        assert_eq!(store.count_conflicts_filtered(Some("f2")).unwrap(), 7);
        assert_eq!(store.count_conflicts_filtered(Some("missing")).unwrap(), 0);
        let p1 = store.list_conflicts_page(None, 100, 0).unwrap();
        let p2 = store.list_conflicts_page(None, 100, 100).unwrap();
        assert_eq!(p1.len(), 100);
        assert_eq!(p2.len(), 32);
        assert_eq!(p1[0].relpath, "b6.txt", "最新插入的记录应排在最前");
        assert!(
            p1.iter().all(|a| p2.iter().all(|b| a.id != b.id)),
            "不同分页之间不能出现重复记录"
        );
        let f1_p2 = store.list_conflicts_page(Some("f1"), 100, 100).unwrap();
        assert_eq!(f1_p2.len(), 25, "按文件夹筛选时 offset=100 应跳过前 100 条 f1");
        assert!(f1_p2.iter().all(|r| r.folder_id == "f1"));
        assert_eq!(
            store.list_conflicts(Some("f2"), 100).unwrap().len(),
            7,
            "旧 list_conflicts 包装保持 offset=0 兼容"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn fix_tombstone_records_size_for_max_bytes_filter() {
        let (dir, store) = temp_store("store-tomb-size");
        let big = 200 * 1024 * 1024;
        store.upsert_file("f", "big.bin", big, 12345, "hash200").unwrap();
        store.add_tombstone("f", "big.bin", "hash200", None).unwrap();
        let tomb = store.get_tombstone("f", "big.bin").unwrap().unwrap();
        assert_eq!(tomb.size, big, "墓碑应继承 files 台账里的删除前大小");
        assert_eq!(store.list_tombstones("f").unwrap().get("big.bin").unwrap().size, big);
        let matcher = crate::ignore::IgnoreMatcher::new(&[], 100);
        assert!(!matcher.ignored_path("big.bin", 0), "size=0 会绕过超限判断（调用方必须传真实 size）");
        assert!(matcher.ignored_path("big.bin", tomb.size as u64), "用墓碑真实大小后超限过滤必须命中");

        store.add_tombstone("f", "unknown.txt", "h", None).unwrap();
        assert_eq!(store.get_tombstone("f", "unknown.txt").unwrap().unwrap().size, -1, "台账无记录时 size=-1 回退不误伤");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
