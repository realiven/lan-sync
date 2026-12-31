//! 目录扫描：清单、哈希缓存、缺失检测。
//!
//! 扫描在后台线程执行；哈希并行但受 workers 限制，防止机械盘被随机寻道拖垮。
//! 命中忽略/超限/符号链接/读不到/仍在变化的路径绝不进入“缺失”判定。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use serde::Serialize;

use crate::config::FolderConfig;
use crate::hashing::{hash_file, new_hasher, HashError, CHUNK};
use crate::ignore::IgnoreMatcher;
use crate::store::{FileRecord, Store};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FileEntry {
    pub relpath: String,
    pub size: i64,
    pub mtime_ns: i64,
    pub hash: String,
}

#[derive(Debug)]
pub struct ScanResult {
    pub folder_id: String,
    pub manifest: BTreeMap<String, FileEntry>,
    pub missing: Vec<String>,
    pub errors: Vec<(String, String)>,
    pub files: usize,
    pub total_bytes: i64,
    pub hashed: usize,
    pub skipped_large: usize,
    pub duration: f64,
    pub digest: String,
    /// 本轮未进入 manifest、但也不能当作“已删除”的路径。
    pub excluded: HashSet<String>,
    pub unreadable: HashSet<String>,
    pub skipped_symlinks: usize,
    /// 所有未忽略、可读的目录相对路径 → 目录 mtime。v2 协议用它同步
    /// 空目录与目录删除；读不到的目录不会出现在这里。mtime 用于和
    /// 目录墓碑比较，判断“删除后重建”还是“旧目录该删”。
    pub dirs: BTreeMap<String, i64>,
    /// 台账里存在但本轮扫描缺失的目录（不含被忽略/读不到的路径）。
    pub missing_dirs: Vec<String>,
}

#[derive(Clone)]
struct Candidate {
    relpath: String,
    size: i64,
    mtime_ns: i64,
    cached: Option<String>,
}

struct WalkState {
    candidates: Vec<Candidate>,
    errors: Vec<(String, String)>,
    excluded: HashSet<String>,
    unreadable: HashSet<String>,
    skipped_large: usize,
    skipped_symlinks: usize,
    dirs: BTreeMap<String, i64>,
}

pub fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

pub fn scan_folder(
    store: &Store,
    folder: &FolderConfig,
    matcher: &IgnoreMatcher,
    cancel: &AtomicBool,
    max_workers: usize,
    on_progress: Option<&(dyn Fn(usize, usize) + Sync)>,
) -> Result<ScanResult> {
    let started = Instant::now();
    let root = PathBuf::from(&folder.path);
    if !root.is_dir() {
        return Err(anyhow!("共享文件夹不可用: {}", root.display()));
    }
    let cached_rows = store.list_files(&folder.id)?;

    let mut state = WalkState {
        candidates: Vec::new(),
        errors: Vec::new(),
        excluded: HashSet::new(),
        unreadable: HashSet::new(),
        skipped_large: 0,
        skipped_symlinks: 0,
        dirs: BTreeMap::new(),
    };
    walk(
        &root,
        "",
        matcher,
        cancel,
        &cached_rows,
        &mut state,
    )?;

    let mut manifest: BTreeMap<String, FileEntry> = BTreeMap::new();
    let mut pending: Vec<Candidate> = Vec::new();
    for candidate in state.candidates {
        if let Some(hash) = candidate.cached.clone() {
            manifest.insert(
                candidate.relpath.clone(),
                FileEntry {
                    relpath: candidate.relpath,
                    size: candidate.size,
                    mtime_ns: candidate.mtime_ns,
                    hash,
                },
            );
        } else {
            pending.push(candidate);
        }
    }

    let total = pending.len();
    let mut hashed = 0usize;
    if total > 0 {
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<(String, Option<String>, Option<String>)>> = Mutex::new(Vec::new());
        let workers = max_workers.clamp(1, 8).min(total);
        let pending_ref = &pending;
        let results_ref = &results;
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= pending_ref.len() {
                        break;
                    }
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let candidate = &pending_ref[index];
                    let path = root.join(&candidate.relpath);
                    let outcome = match hash_file(&path, CHUNK, cancel) {
                        Ok(digest) => match std::fs::metadata(&path) {
                            Ok(meta)
                                if meta.len() as i64 == candidate.size
                                    && mtime_ns(&meta) == candidate.mtime_ns =>
                            {
                                (candidate.relpath.clone(), Some(digest), None)
                            }
                            Ok(_) => (
                                candidate.relpath.clone(),
                                None,
                                Some("文件仍在变化，等待下一轮".to_string()),
                            ),
                            Err(err) => (candidate.relpath.clone(), None, Some(err.to_string())),
                        },
                        Err(HashError::Cancelled) => (candidate.relpath.clone(), None, None),
                        Err(HashError::Io(err)) => {
                            (candidate.relpath.clone(), None, Some(err.to_string()))
                        }
                    };
                    results_ref.lock().unwrap().push(outcome);
                });
            }
        });
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("扫描已取消"));
        }
        let pending_by_rel: std::collections::HashMap<&str, &Candidate> =
            pending.iter().map(|c| (c.relpath.as_str(), c)).collect();
        for (relpath, digest, error) in results.lock().unwrap().drain(..) {
            if let Some(digest) = digest {
                if let Some(candidate) = pending_by_rel.get(relpath.as_str()) {
                    manifest.insert(
                        relpath.clone(),
                        FileEntry {
                            relpath,
                            size: candidate.size,
                            mtime_ns: candidate.mtime_ns,
                            hash: digest,
                        },
                    );
                    hashed += 1;
                }
            } else if let Some(error) = error {
                state.unreadable.insert(relpath.clone());
                state.errors.push((relpath, error));
            }
        }
        if let Some(progress) = on_progress {
            progress(hashed, total);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow!("扫描已取消"));
    }

    let covered = |rel: &str| -> bool {
        if state.unreadable.contains("") {
            return true;
        }
        for prefix in state.excluded.iter().chain(state.unreadable.iter()) {
            if prefix.is_empty() {
                continue;
            }
            if rel == prefix || rel.starts_with(&format!("{}/", prefix.trim_end_matches('/'))) {
                return true;
            }
        }
        false
    };

    let mut missing: Vec<String> = cached_rows
        .keys()
        .filter(|rel| !manifest.contains_key(*rel) && !covered(rel))
        .cloned()
        .collect();
    missing.sort();

    // 台账读取失败必须向上报错：吞掉错误会把目录缺失判定悄悄清空，
    // 让对端据此误删目录或长期漏同步。
    let cached_dirs = store.list_dirs(&folder.id)?;
    let mut missing_dirs: Vec<String> = cached_dirs
        .iter()
        .filter(|rel| !state.dirs.contains_key(*rel) && !covered(rel))
        .cloned()
        .collect();
    missing_dirs.sort();

    let mut hasher = new_hasher();
    use blake2::Digest;
    for (rel, entry) in &manifest {
        blake2::digest::Update::update(
            &mut hasher,
            format!("{rel}\0{}:{}:{}\n", entry.size, entry.mtime_ns, entry.hash).as_bytes(),
        );
    }
    // 目录变化也要影响 digest（仅目录存在性与名称；目录 mtime 不同步给对端，
    // 临时文件增删改了子目录 mtime 不应触发整份清单重写与拨号器唤醒）。
    for rel in state.dirs.keys() {
        blake2::digest::Update::update(&mut hasher, format!("D:{rel}\n").as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    let total_bytes = manifest.values().map(|e| e.size).sum();
    Ok(ScanResult {
        folder_id: folder.id.clone(),
        files: manifest.len(),
        manifest,
        missing,
        errors: state.errors,
        total_bytes,
        hashed,
        skipped_large: state.skipped_large,
        duration: started.elapsed().as_secs_f64(),
        digest,
        excluded: state.excluded,
        unreadable: state.unreadable,
        skipped_symlinks: state.skipped_symlinks,
        dirs: state.dirs,
        missing_dirs,
    })
}

fn walk(
    root: &Path,
    rel_dir: &str,
    matcher: &IgnoreMatcher,
    cancel: &AtomicBool,
    cached_rows: &HashMap<String, FileRecord>,
    state: &mut WalkState,
) -> Result<()> {
    // 显式栈迭代遍历，不用递归：极深目录树（本地解压或异常对端）不会撑爆线程栈。
    // 栈底是根目录；子目录按名字反序压栈，弹出顺序仍是名字升序。
    let root_rel = rel_dir.to_string();
    let root_path = if root_rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(&root_rel)
    };
    let mut stack: Vec<(String, PathBuf)> = vec![(root_rel, root_path)];
    while let Some((rel_dir, dir_path)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("扫描已取消"));
        }
        let entries = match std::fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(err) => {
                // 读不到的目录整棵子树都不能当作“已删除”。
                // 根目录读不到必须记入 errors，界面和日志才能显示错误而不是空清单。
                if rel_dir.is_empty() {
                    state
                        .errors
                        .push((String::new(), format!("无法读取共享文件夹根目录: {err}")));
                }
                state.unreadable.insert(rel_dir.clone());
                continue;
            }
        };
        let mut dirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    state.unreadable.insert(rel_dir.clone());
                    state.errors.push((rel_dir.clone(), err.to_string()));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) => {
                    state.unreadable.insert(rel.clone());
                    state.errors.push((rel, err.to_string()));
                    continue;
                }
            };
            let file_type = meta.file_type();
            // 除了符号链接，Windows 目录联接（junction）等重解析点的 file_type().is_symlink()
            // 也是 false：必须按 FILE_ATTRIBUTE_REPARSE_POINT 一并跳过，否则会把共享目录外的
            // 内容当普通子目录同步出去；自指联接还会形成 loop/loop/... 无限递归。
            // 例外：OneDrive 等「文件随选」云占位文件（普通文件 + RECALL 标志）不是链接，
            // 应当正常同步（哈希时触发系统按需下载），不能一刀切当链接跳过导致云端文件静默不同步。
            if file_type.is_symlink() || (is_reparse_point(&meta) && !is_cloud_placeholder(&meta)) {
                state.excluded.insert(rel);
                state.skipped_symlinks += 1;
                continue;
            }
            if file_type.is_dir() {
                if matcher.ignored_dir(&name, &rel) {
                    state.excluded.insert(rel);
                } else {
                    // v2：记录可读目录本身与 mtime，供对端创建空目录/传播目录删除。
                    state.dirs.insert(rel.clone(), mtime_ns(&meta));
                    let child_rel = if rel_dir.is_empty() {
                        name
                    } else {
                        format!("{rel_dir}/{name}")
                    };
                    dirs.push((child_rel, path));
                }
                continue;
            }
            if !file_type.is_file() {
                state.excluded.insert(rel);
                continue;
            }
            let size = meta.len() as i64;
            let mtime = mtime_ns(&meta);
            if matcher.ignored_file(&name, &rel, size as u64) {
                if matcher.max_bytes() > 0 && size as u64 > matcher.max_bytes() {
                    state.skipped_large += 1;
                }
                state.excluded.insert(rel);
                continue;
            }
            let cached = cached_rows
                .get(&rel)
                .filter(|row| row.size == size && row.mtime_ns == mtime)
                .map(|row| row.hash.clone());
            state.candidates.push(Candidate {
                relpath: rel,
                size,
                mtime_ns: mtime,
                cached,
            });
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        for item in dirs.into_iter().rev() {
            stack.push(item);
        }
    }
    Ok(())
}

/// 纯逻辑判定是否为云按需占位文件（普通文件、非链接，且带微软公开 RECALL 属性位）。
/// OneDrive Files On-Demand 云端占位文件同时带 0x0400 重解析属性与下面的 RECALL 位；
/// 而目录联接/挂载点即使属性位相似也因是目录被排除，绝不穿透遍历目录外内容。
fn cloud_placeholder_attrs(is_file: bool, is_symlink: bool, attrs: u32) -> bool {
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    is_file
        && !is_symlink
        && (attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN)) != 0
}

pub(crate) fn is_cloud_placeholder(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let ft = meta.file_type();
        cloud_placeholder_attrs(ft.is_file(), ft.is_symlink(), meta.file_attributes())
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// 是否为重解析点（符号链接、junction、卷挂载点等）。Windows 上 junction 的
/// `FileType::is_symlink()` 为 false，但 `FILE_ATTRIBUTE_REPARSE_POINT`（0x400）一定置位。
pub(crate) fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn manifest_as_records(manifest: &BTreeMap<String, FileEntry>) -> Vec<FileRecord> {
    manifest
        .values()
        .map(|e| FileRecord {
            relpath: e.relpath.clone(),
            size: e.size,
            mtime_ns: e.mtime_ns,
            hash: e.hash.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ignore::IgnoreMatcher;
    use std::sync::atomic::AtomicBool;

    fn setup(name: &str) -> (PathBuf, PathBuf, Store, FolderConfig) {
        let dir = crate::testutil::test_dir(name);
        let shared = dir.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let store = Store::open(&dir.join("data").join("state.db")).unwrap();
        let folder = FolderConfig {
            id: "f".to_string(),
            path: shared.to_string_lossy().into_owned(),
            name: "f".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: Vec::new(),
        };
        (dir, shared, store, folder)
    }

    #[test]
    fn scans_and_hashes_respecting_ignore() {
        let (dir, shared, store, folder) = setup("scanner-basic");
        std::fs::write(shared.join("a.txt"), b"aaa").unwrap();
        std::fs::write(shared.join("junk.tmp"), b"tmp").unwrap();
        std::fs::write(shared.join("sub").join("b.txt"), b"bbb").unwrap();
        std::fs::create_dir_all(shared.join(".git")).unwrap();
        std::fs::write(shared.join(".git").join("config"), b"x").unwrap();
        let matcher = IgnoreMatcher::new(&["*.tmp".to_string(), ".git/".to_string()], 0);
        let cancel = AtomicBool::new(false);
        let result = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert_eq!(result.files, 2);
        assert_eq!(result.hashed, 2);
        assert!(result.manifest.contains_key("a.txt"));
        assert!(result.manifest.contains_key("sub/b.txt"));
        assert!(!result.manifest.contains_key("junk.tmp"));
        assert_eq!(
            result.manifest.get("a.txt").unwrap().hash,
            crate::hashing::hash_bytes(b"aaa")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_scan_uses_hash_cache() {
        let (dir, shared, store, folder) = setup("scanner-cache");
        std::fs::write(shared.join("a.txt"), b"aaa").unwrap();
        let matcher = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let first = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        store
            .upsert_files(&folder.id, &manifest_as_records(&first.manifest))
            .unwrap();
        let second = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert_eq!(second.hashed, 0);
        assert_eq!(second.files, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_changes() {
        let (dir, shared, store, folder) = setup("scanner-change");
        let path = shared.join("a.txt");
        std::fs::write(&path, b"aaa").unwrap();
        let matcher = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let first = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        store
            .upsert_files(&folder.id, &manifest_as_records(&first.manifest))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"aab").unwrap();
        let second = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert_eq!(second.hashed, 1);
        assert_eq!(
            second.manifest.get("a.txt").unwrap().hash,
            crate::hashing::hash_bytes(b"aab")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_missing() {
        let (dir, shared, store, folder) = setup("scanner-missing");
        let path = shared.join("a.txt");
        std::fs::write(&path, b"aaa").unwrap();
        let matcher = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let first = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        store
            .upsert_files(&folder.id, &manifest_as_records(&first.manifest))
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let second = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert_eq!(second.missing, vec!["a.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_ignore_rule_does_not_delete() {
        let (dir, shared, store, folder) = setup("scanner-ignore-new");
        std::fs::write(shared.join("a.tmp"), b"aaa").unwrap();
        let allow = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let first = scan_folder(&store, &folder, &allow, &cancel, 2, None).unwrap();
        store
            .upsert_files(&folder.id, &manifest_as_records(&first.manifest))
            .unwrap();
        let deny = IgnoreMatcher::new(&["*.tmp".to_string()], 0);
        let second = scan_folder(&store, &folder, &deny, &cancel, 2, None).unwrap();
        assert!(second.missing.is_empty());
        assert!(second.excluded.contains("a.tmp"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_directory_hides_children_without_delete() {
        let (dir, shared, store, folder) = setup("scanner-ignore-dir");
        std::fs::write(shared.join("sub").join("a.txt"), b"aaa").unwrap();
        let allow = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let first = scan_folder(&store, &folder, &allow, &cancel, 2, None).unwrap();
        store
            .upsert_files(&folder.id, &manifest_as_records(&first.manifest))
            .unwrap();
        let deny = IgnoreMatcher::new(&["sub/".to_string()], 0);
        let second = scan_folder(&store, &folder, &deny, &cancel, 2, None).unwrap();
        assert!(second.missing.is_empty());
        assert!(second.excluded.contains("sub"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_file_is_skipped_not_deleted() {
        let (dir, shared, store, folder) = setup("scanner-oversize");
        std::fs::write(shared.join("big.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
        let matcher = IgnoreMatcher::new(&[], 1);
        let cancel = AtomicBool::new(false);
        let result = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert_eq!(result.skipped_large, 1);
        assert!(result.excluded.contains("big.bin"));
        assert!(result.missing.is_empty());
        assert_eq!(result.files, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_collects_directories() {
        let (dir, shared, store, folder) = setup("scanner-dirs");
        std::fs::create_dir_all(shared.join("empty")).unwrap();
        std::fs::create_dir_all(shared.join("docs").join("deep")).unwrap();
        std::fs::write(shared.join("docs").join("a.txt"), b"a").unwrap();
        let matcher = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let result = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert!(result.dirs.contains_key("empty"), "空目录也必须在清单里");
        assert!(result.dirs.contains_key("docs"));
        assert!(result.dirs.contains_key("docs/deep"));
        // setup() 预建了 shared/sub，加上 empty/docs/docs/deep 共 4 个。
        assert_eq!(result.dirs.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_directory_not_in_dirs() {
        let (dir, shared, store, folder) = setup("scanner-dirs-ignore");
        std::fs::create_dir_all(shared.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(shared.join("keep")).unwrap();
        let matcher = IgnoreMatcher::new(&[".git/".to_string()], 0);
        let cancel = AtomicBool::new(false);
        let result = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert!(!result.dirs.contains_key(".git"));
        assert!(!result.dirs.contains_key(".git/objects"));
        assert!(result.dirs.contains_key("keep"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn junction_reparse_points_are_excluded_not_followed() {
        let (dir, shared, store, folder) = setup("scanner-junction");
        std::fs::write(shared.join("a.txt"), b"aaa").unwrap();
        // 外部目录（共享范围外）：不能被 junction 带进同步清单。
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        let jlink = shared.join("jlink");
        let loop_link = shared.join("loop");
        let ok1 = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&jlink)
            .arg(&outside)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let ok2 = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&loop_link)
            .arg(&shared)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !(ok1 && ok2) {
            // 极少数不支持创建 junction 的文件系统（如 FAT32）跳过。
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let matcher = IgnoreMatcher::new(&[], 0);
        let cancel = AtomicBool::new(false);
        let result = scan_folder(&store, &folder, &matcher, &cancel, 2, None).unwrap();
        assert!(result.manifest.contains_key("a.txt"));
        assert!(result.excluded.contains("jlink"));
        assert!(result.excluded.contains("loop"));
        assert!(!result.dirs.contains_key("jlink"));
        assert!(!result.dirs.contains_key("loop"));
        assert!(result.missing.is_empty(), "跳过 junction 不应产生缺失墓碑");
        assert!(
            result.manifest.keys().all(|k| !k.starts_with("jlink/")
                && !k.starts_with("loop/")),
            "junction 指向的共享外文件不能被同步"
        );
        // 用 remove_dir 只摘除 junction 本身，不碰目标目录内容。
        assert!(std::fs::remove_dir(&jlink).is_ok());
        assert!(std::fs::remove_dir(&loop_link).is_ok());
        assert!(outside.join("secret.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn fix_cloud_placeholder_attrs_exempts_only_cloud_files() {
        const REPARSE: u32 = 0x0400;
        const RECALL_DATA: u32 = 0x0040_0000;
        const RECALL_OPEN: u32 = 0x0004_0000;
        assert!(cloud_placeholder_attrs(true, false, REPARSE | RECALL_DATA));
        assert!(cloud_placeholder_attrs(true, false, REPARSE | RECALL_OPEN));
        assert!(!cloud_placeholder_attrs(false, false, REPARSE | RECALL_DATA), "junction 目录绝不豁免");
        assert!(!cloud_placeholder_attrs(true, true, REPARSE | RECALL_DATA), "符号链接绝不豁免");
        assert!(!cloud_placeholder_attrs(true, false, REPARSE), "无 recall 标志的普通重解析文件仍跳过");
    }

}
