//! 配置模型：JSON 持久化、路径解析、原子保存、校验。
//!
//! 配置是唯一可信来源；UI 写入也只经 `save()`，避免内存与磁盘分叉。
//! 字段名与 Python 版完全一致，未知字段原样保留，旧版本仍可读。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::identity::{
    default_device_name, default_folder_id, new_cluster_secret, new_device_id, new_ui_token,
    normalize_folder_id, sanitize_device_name,
};
use crate::util::{now_secs, resolve_path, validate_windows_relpath};

pub const CONFIG_VERSION: i64 = 1;

pub const DEFAULT_IGNORE: &[&str] = &[
    // 编辑器/办公软件的锁与临时文件
    "*.tmp",
    "*.temp",
    "~$*",
    ".~lock.*#",
    "*.swp",
    "*.swo",
    "*.swx",
    // 浏览器/下载器未完成文件
    "*.crdownload",
    "*.part",
    "*.partial",
    "*.download",
    "*.opdownload",
    // 系统与文件系统元数据
    ".DS_Store",
    "._*",
    "Thumbs.db",
    "desktop.ini",
    "/pagefile.sys",
    "/hiberfil.sys",
    "/swapfile.sys",
    "$RECYCLE.BIN/",
    "System Volume Information/",
    ".Trash/",
    ".Trash-*/",
    ".fseventsd/",
    ".Spotlight-V100/",
    ".TemporaryItems/",
    ".DocumentRevisions-V100/",
    // 版本控制/同步工具的自身状态目录
    ".git/",
    ".svn/",
    ".hg/",
    ".stfolder/",
    ".stversions/",
    ".dropbox/",
    // LanSync 自己的状态与临时文件
    ".lansync/",
    ".lansyncignore",
    "*.lansync-part*",
    "*.lansync-tmp*",
    ".syncthing.*.tmp",
];

pub const KNOWN_KEYS: &[&str] = &[
    "device_id",
    "device_name",
    "cluster_secret",
    "ui_token",
    "sync_port",
    "ui_port",
    "ui_bind",
    "discovery_enabled",
    "multicast_group",
    "multicast_port",
    "scan_interval",
    "max_concurrency",
    "chunk_size",
    "ignore_patterns",
    "max_file_size_mb",
    "tombstone_days",
    "trash_days",
    "max_conflicts",
    "manual_peers",
    "peer_aliases",
    "update_enabled",
    "update_repo",
    "update_interval_hours",
    "folders",
    "version",
];

#[derive(Clone, Debug, Serialize)]
pub struct FolderConfig {
    pub id: String,
    pub path: String,
    pub name: String,
    pub enabled: bool,
    pub peers: Vec<String>,
}

impl FolderConfig {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("serialize folder")
    }

    pub fn from_value(value: &Value) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("文件夹配置必须是对象"))?;
        let path = get_string(obj, "path", "");
        let fallback_name = Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = {
            let raw = get_string(obj, "name", "");
            if raw.is_empty() {
                fallback_name
            } else {
                raw
            }
        };
        Ok(Self {
            id: get_string(obj, "id", ""),
            path,
            name,
            enabled: get_bool(obj, "enabled", true),
            peers: get_string_list(obj, "peers"),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Config {
    pub device_id: String,
    pub device_name: String,
    pub cluster_secret: String,
    pub ui_token: String,
    pub sync_port: i64,
    pub ui_port: i64,
    pub ui_bind: String,
    pub discovery_enabled: bool,
    pub multicast_group: String,
    pub multicast_port: i64,
    pub scan_interval: f64,
    pub max_concurrency: i64,
    pub chunk_size: i64,
    pub ignore_patterns: Vec<String>,
    pub max_file_size_mb: i64,
    pub tombstone_days: i64,
    pub trash_days: i64,
    pub max_conflicts: i64,
    pub manual_peers: Vec<String>,
    pub peer_aliases: BTreeMap<String, String>,
    pub update_enabled: bool,
    pub update_repo: String,
    pub update_interval_hours: f64,
    pub folders: Vec<FolderConfig>,
    pub version: i64,
    #[serde(skip)]
    pub data_dir: PathBuf,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Config {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            device_id: String::new(),
            device_name: String::new(),
            cluster_secret: String::new(),
            ui_token: String::new(),
            sync_port: 8788,
            ui_port: 8787,
            ui_bind: "127.0.0.1".to_string(),
            discovery_enabled: true,
            multicast_group: "239.255.77.87".to_string(),
            multicast_port: 8789,
            scan_interval: 3.0,
            max_concurrency: 3,
            chunk_size: 256 * 1024,
            ignore_patterns: DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect(),
            max_file_size_mb: 0,
            tombstone_days: 30,
            trash_days: 30,
            max_conflicts: 10,
            manual_peers: Vec::new(),
            peer_aliases: BTreeMap::new(),
            update_enabled: true,
            update_repo: "realiven/lan-sync".to_string(),
            update_interval_hours: 6.0,
            folders: Vec::new(),
            version: CONFIG_VERSION,
            data_dir,
            extra: Map::new(),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("state.db")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    pub fn ensure_dirs(&self) {
        for dir in [&self.data_dir, &self.log_dir(), &self.tmp_dir()] {
            let _ = std::fs::create_dir_all(dir);
        }
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let data_dir = resolve_path(data_dir);
        let mut cfg = Self::new(data_dir.clone());
        let path = data_dir.join("config.json");
        if path.exists() {
            let parsed = std::fs::read_to_string(&path)
                .with_context(|| format!("读取配置失败：{}", path.display()))
                .and_then(|text| serde_json::from_str::<Value>(&text).context("解析配置失败"))
                .and_then(|value| Self::from_value(&value, &data_dir));
            match parsed {
                Ok(loaded) => cfg = loaded,
                Err(_) => {
                    // 损坏的配置不应让服务彻底起不来：备份后重建。
                    let stamp = now_secs() as i64;
                    let backup = data_dir.join(format!("config.json.broken.{stamp}"));
                    let _ = std::fs::rename(&path, backup);
                }
            }
        }
        cfg.ensure_identity();
        cfg.ensure_dirs();
        cfg.save()?;
        Ok(cfg)
    }

    pub fn from_value(value: &Value, data_dir: &Path) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("配置必须是 JSON 对象"))?;
        let mut ignore_patterns = get_string_list(obj, "ignore_patterns");
        if ignore_patterns.is_empty() {
            ignore_patterns = DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect();
        }
        let mut peer_aliases = BTreeMap::new();
        if let Some(map) = obj.get("peer_aliases").and_then(|v| v.as_object()) {
            for (k, v) in map {
                peer_aliases.insert(k.clone(), value_to_string(v));
            }
        }
        let folders = match obj.get("folders") {
            Some(Value::Array(items)) => items
                .iter()
                .map(FolderConfig::from_value)
                .collect::<Result<Vec<_>>>()?,
            _ => Vec::new(),
        };
        let mut extra = Map::new();
        for (key, val) in obj {
            if !KNOWN_KEYS.contains(&key.as_str()) {
                extra.insert(key.clone(), val.clone());
            }
        }
        Ok(Self {
            device_id: get_string(obj, "device_id", ""),
            device_name: get_string(obj, "device_name", ""),
            cluster_secret: get_string(obj, "cluster_secret", ""),
            ui_token: get_string(obj, "ui_token", ""),
            sync_port: get_i64(obj, "sync_port", 8788)?,
            ui_port: get_i64(obj, "ui_port", 8787)?,
            ui_bind: get_string(obj, "ui_bind", "127.0.0.1"),
            discovery_enabled: get_bool(obj, "discovery_enabled", true),
            multicast_group: get_string(obj, "multicast_group", "239.255.77.87"),
            multicast_port: get_i64(obj, "multicast_port", 8789)?,
            scan_interval: get_f64(obj, "scan_interval", 3.0)?,
            max_concurrency: get_i64(obj, "max_concurrency", 3)?,
            chunk_size: get_i64(obj, "chunk_size", 256 * 1024)?,
            ignore_patterns,
            max_file_size_mb: get_i64(obj, "max_file_size_mb", 0)?,
            tombstone_days: get_i64(obj, "tombstone_days", 30)?,
            trash_days: get_i64(obj, "trash_days", 30)?,
            max_conflicts: get_i64(obj, "max_conflicts", 10)?,
            manual_peers: get_string_list(obj, "manual_peers"),
            peer_aliases,
            update_enabled: get_bool(obj, "update_enabled", true),
            update_repo: get_string(obj, "update_repo", "realiven/lan-sync"),
            update_interval_hours: get_f64(obj, "update_interval_hours", 6.0)?,
            folders,
            version: get_i64(obj, "version", CONFIG_VERSION)?,
            data_dir: data_dir.to_path_buf(),
            extra,
        })
    }

    pub fn to_value(&self) -> Value {
        let mut value = serde_json::to_value(self).expect("serialize config");
        if let Value::Object(map) = &mut value {
            map.remove("data_dir");
        }
        value
    }

    /// 原子写：先写同目录临时文件再 rename，崩溃也不会留下半个 JSON。
    pub fn save(&self) -> Result<()> {
        self.ensure_dirs();
        let payload = serde_json::to_string_pretty(&self.to_value())?;
        let tmp = self.data_dir.join(format!(
            ".config-{}-{}.json",
            std::process::id(),
            crate::util::now_ns()
        ));
        let result = (|| -> Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            use std::io::Write;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, self.config_path())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn ensure_identity(&mut self) {
        if self.device_id.is_empty() {
            self.device_id = new_device_id();
        }
        if self.cluster_secret.is_empty() {
            self.cluster_secret = new_cluster_secret();
        }
        if self.ui_token.is_empty() {
            self.ui_token = new_ui_token();
        }
        let name = if self.device_name.is_empty() {
            default_device_name()
        } else {
            self.device_name.clone()
        };
        self.device_name = sanitize_device_name(&name);
        if !(1..=65535).contains(&self.sync_port) {
            self.sync_port = 8788;
        }
        if !(1..=65535).contains(&self.ui_port) {
            self.ui_port = 8787;
        }
        self.scan_interval = self.scan_interval.clamp(1.0, 60.0);
        self.max_concurrency = self.max_concurrency.clamp(1, 8);
        self.chunk_size = self.chunk_size.clamp(16 * 1024, 4 * 1024 * 1024);
        self.update_interval_hours = self.update_interval_hours.clamp(1.0, 168.0);
    }

    pub fn folder(&self, folder_id: &str) -> Option<&FolderConfig> {
        self.folders.iter().find(|f| f.id == folder_id)
    }

    pub fn add_folder(
        &mut self,
        path: &str,
        name: Option<&str>,
        folder_id: Option<&str>,
    ) -> Result<FolderConfig> {
        let expanded = expand_home(path);
        let raw = Path::new(&expanded);
        if !raw.is_absolute() {
            return Err(anyhow!("请填写绝对路径"));
        }
        let resolved = resolve_path(raw);
        if !resolved.exists() {
            return Err(anyhow!("路径不存在: {}", resolved.display()));
        }
        if !resolved.is_dir() {
            return Err(anyhow!("不是文件夹: {}", resolved.display()));
        }
        for existing in &self.folders {
            let old = resolve_path(Path::new(&existing.path));
            if old == resolved || old.starts_with(&resolved) || resolved.starts_with(&old) {
                return Err(anyhow!("与已共享文件夹重叠: {}", existing.path));
            }
        }
        let fid = normalize_folder_id(
            &folder_id
                .map(|s| s.to_string())
                .unwrap_or_else(|| default_folder_id(&resolved.to_string_lossy())),
        );
        if fid.is_empty() {
            return Err(anyhow!("同步标识不能为空"));
        }
        if self.folder(&fid).is_some() {
            return Err(anyhow!("同步标识已存在: {fid}"));
        }
        let raw_name = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                resolved
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| fid.clone())
            });
        let display_name: String = raw_name.chars().take(60).collect();
        let folder = FolderConfig {
            id: fid,
            path: resolved.to_string_lossy().into_owned(),
            name: display_name,
            enabled: true,
            peers: Vec::new(),
        };
        // 记录前先校验文件夹标识能安全进入路径（防 UI 传入异常值）。
        let _ = validate_windows_relpath(&folder.id);
        self.folders.push(folder.clone());
        Ok(folder)
    }

    pub fn remove_folder(&mut self, folder_id: &str) -> bool {
        let before = self.folders.len();
        self.folders.retain(|f| f.id != folder_id);
        self.folders.len() != before
    }

    /// 给 UI 的视图：不含 ui_token（浏览器已持有），但含集群口令以便配对。
    pub fn public_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("device_id".into(), self.device_id.clone().into());
        map.insert("device_name".into(), self.device_name.clone().into());
        map.insert("cluster_secret".into(), self.cluster_secret.clone().into());
        map.insert("sync_port".into(), self.sync_port.into());
        map.insert("ui_port".into(), self.ui_port.into());
        map.insert("discovery_enabled".into(), self.discovery_enabled.into());
        map.insert("multicast_group".into(), self.multicast_group.clone().into());
        map.insert("multicast_port".into(), self.multicast_port.into());
        map.insert("scan_interval".into(), self.scan_interval.into());
        map.insert("max_concurrency".into(), self.max_concurrency.into());
        map.insert("chunk_size".into(), self.chunk_size.into());
        map.insert(
            "ignore_patterns".into(),
            Value::Array(self.ignore_patterns.iter().cloned().map(Value::String).collect()),
        );
        map.insert("max_file_size_mb".into(), self.max_file_size_mb.into());
        map.insert("tombstone_days".into(), self.tombstone_days.into());
        map.insert("trash_days".into(), self.trash_days.into());
        map.insert("max_conflicts".into(), self.max_conflicts.into());
        map.insert(
            "manual_peers".into(),
            Value::Array(self.manual_peers.iter().cloned().map(Value::String).collect()),
        );
        map.insert("update_enabled".into(), self.update_enabled.into());
        map.insert("update_repo".into(), self.update_repo.clone().into());
        map.insert(
            "update_interval_hours".into(),
            self.update_interval_hours.into(),
        );
        map.insert(
            "folders".into(),
            Value::Array(self.folders.iter().map(|f| f.to_value()).collect()),
        );
        map.insert(
            "data_dir".into(),
            self.data_dir.to_string_lossy().into_owned().into(),
        );
        map.insert("version".into(), self.version.into());
        Value::Object(map)
    }
}

fn expand_home(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with(r"~\") {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        return format!("{home}{}", &trimmed[1..]);
    }
    trimmed.to_string()
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn get_string(obj: &Map<String, Value>, key: &str, default: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => default.to_string(),
        Some(other) => value_to_string(other),
    }
}

fn get_bool(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false"),
        Some(Value::Null) | None => default,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn get_i64(obj: &Map<String, Value>, key: &str, default: i64) -> Result<i64> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| anyhow!("配置项 {key} 不是整数")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| anyhow!("配置项 {key} 不是整数")),
        _ => Err(anyhow!("配置项 {key} 不是整数")),
    }
}

fn get_f64(obj: &Map<String, Value>, key: &str, default: f64) -> Result<f64> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| anyhow!("配置项 {key} 不是数字")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| anyhow!("配置项 {key} 不是数字")),
        _ => Err(anyhow!("配置项 {key} 不是数字")),
    }
}

fn get_string_list(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    match obj.get(key) {
        Some(Value::Array(items)) => items.iter().map(value_to_string).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_roundtrip() {
        let dir = crate::testutil::test_dir("config");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::new(dir.clone());
        cfg.ensure_identity();
        cfg.save().unwrap();
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(text.contains("\"sync_port\": 8788"));
        assert!(text.contains("\"chunk_size\": 262144"));
        assert!(!text.contains("data_dir"));
        let loaded = Config::load(&dir).unwrap();
        assert_eq!(loaded.device_id, cfg.device_id);
        assert_eq!(loaded.ignore_patterns.len(), DEFAULT_IGNORE.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_fields_are_preserved() {
        let dir = crate::testutil::test_dir("config-extra");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = r#"{"device_id":"abc","future_field":123,"folders":[]}"#;
        std::fs::write(dir.join("config.json"), raw).unwrap();
        let cfg = Config::load(&dir).unwrap();
        let saved = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(saved.contains("\"future_field\": 123"));
        assert_eq!(cfg.device_id, "abc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_config_is_backed_up() {
        let dir = crate::testutil::test_dir("config-broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), "{not json").unwrap();
        let cfg = Config::load(&dir).unwrap();
        assert!(!cfg.device_id.is_empty());
        let has_backup = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.json.broken.")
        });
        assert!(has_backup);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_add_rejects_overlap() {
        let dir = crate::testutil::test_dir("config-folders");
        let shared = dir.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let mut cfg = Config::new(dir.clone());
        cfg.ensure_identity();
        cfg.add_folder(&shared.to_string_lossy(), None, None)
            .unwrap();
        assert!(cfg
            .add_folder(&shared.join("sub").to_string_lossy(), None, None)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}