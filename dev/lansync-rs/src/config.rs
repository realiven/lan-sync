//! 配置模型：JSON 持久化、路径解析、原子保存、校验。
//!
//! 配置是唯一可信来源；UI 写入也只经 `save()`，避免内存与磁盘分叉。
//! 字段名保持稳定，未知字段原样保留。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::identity::{
    default_device_name, default_folder_id, new_cluster_secret, new_device_id, new_ui_token,
    normalize_folder_id, sanitize_device_name,
};
use crate::util::{now_ns, resolve_path, validate_windows_relpath};

pub const CONFIG_VERSION: i64 = 2;

/// 界面主题：跟随系统 / 始终浅色 / 始终深色。未知值回退为跟随系统。
pub fn normalize_theme(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => "system",
    }
}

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
    ".syncthing.*.tmp",
];

pub const KNOWN_KEYS: &[&str] = &[
    "device_id",
    "device_name",
    "device_key",
    "peer_keys",
    "cluster_secret",
    "ui_token",
    "sync_port",
    "ui_port",
    "ui_bind",
    "theme",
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
    "share_offers",
    "share_notices",
    "version",
];

#[derive(Clone, Debug, Serialize)]
pub struct FolderConfig {
    pub id: String,
    pub path: String,
    pub name: String,
    pub enabled: bool,
    /// 已接受授权的设备（只有这些设备可以同步该文件夹）。
    pub peers: Vec<String>,
    /// 已发出共享邀请、但对方尚未接受的设备。
    pub pending: Vec<String>,
}

impl FolderConfig {
    /// 默认拒绝：未显式授权的设备不能同步该文件夹。
    pub fn allows(&self, device_id: &str) -> bool {
        !device_id.is_empty() && self.peers.iter().any(|peer| peer == device_id)
    }

    /// 确认对方接受了共享邀请。只有本机确实发过邀请（在 pending 里）
    /// 才生效，防止对端主动发 accept 把自己加进白名单。
    pub fn confirm_invite(&mut self, device_id: &str) -> bool {
        if !self.pending.iter().any(|peer| peer == device_id) {
            return false;
        }
        self.pending.retain(|peer| peer != device_id);
        if !self.peers.iter().any(|peer| peer == device_id) {
            self.peers.push(device_id.to_string());
        }
        true
    }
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
            pending: get_string_list(obj, "pending"),
        })
    }
}

/// 收到的共享邀请（对方允许本机同步其文件夹，等待本机接受）。
#[derive(Clone, Debug, Serialize)]
pub struct ShareOffer {
    pub folder_id: String,
    pub name: String,
    pub peer_id: String,
    pub peer_name: String,
    pub created_at: f64,
}

impl ShareOffer {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("serialize share offer")
    }

    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let folder_id = obj.get("folder_id")?.as_str()?.trim().to_string();
        let peer_id = obj.get("peer_id")?.as_str()?.trim().to_string();
        if folder_id.is_empty() || peer_id.is_empty() || folder_id.len() > 64 || peer_id.len() > 64 {
            return None;
        }
        Some(Self {
            folder_id,
            name: get_string(obj, "name", "").chars().take(60).collect(),
            peer_id,
            peer_name: get_string(obj, "peer_name", "").chars().take(60).collect(),
            created_at: get_f64(obj, "created_at", 0.0).unwrap_or(0.0),
        })
    }
}

/// 需要发给对端的共享通知：接受、拒绝、撤销。
#[derive(Clone, Debug, Serialize)]
pub struct ShareNotice {
    pub folder_id: String,
    pub peer_id: String,
    /// accept / reject / revoke
    pub kind: String,
}

impl ShareNotice {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("serialize share notice")
    }

    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let folder_id = obj.get("folder_id")?.as_str()?.trim().to_string();
        let peer_id = obj.get("peer_id")?.as_str()?.trim().to_string();
        let kind = get_string(obj, "kind", "");
        if folder_id.is_empty()
            || peer_id.is_empty()
            || !matches!(kind.as_str(), "accept" | "reject" | "revoke")
        {
            return None;
        }
        Some(Self {
            folder_id,
            peer_id,
            kind,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Config {
    pub device_id: String,
    pub device_name: String,
    /// 本机设备身份私钥（ECDSA P-256 blob 的十六进制）；只保存在本机配置中。
    pub device_key: String,
    /// 已授权对端 device_id → 设备身份公钥（十六进制 blob）。
    pub peer_keys: BTreeMap<String, String>,
    pub cluster_secret: String,
    pub ui_token: String,
    pub sync_port: i64,
    pub ui_port: i64,
    pub ui_bind: String,
    /// 界面主题：system（跟随系统）/ light（浅色）/ dark（深色）。
    pub theme: String,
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
    /// 收到的共享邀请，等待本机接受或拒绝。
    pub share_offers: Vec<ShareOffer>,
    /// 待发送给对端的共享通知（接受/拒绝/撤销）。
    pub share_notices: Vec<ShareNotice>,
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
            device_key: String::new(),
            peer_keys: BTreeMap::new(),
            cluster_secret: String::new(),
            ui_token: String::new(),
            sync_port: 8788,
            ui_port: 8787,
            ui_bind: "127.0.0.1".to_string(),
            theme: "system".to_string(),
            discovery_enabled: true,
            multicast_group: "239.255.77.87".to_string(),
            multicast_port: 8789,
            scan_interval: 10.0,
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
            share_offers: Vec::new(),
            share_notices: Vec::new(),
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
        let (mut cfg, original) = Self::load_with_original(data_dir)?;
        cfg.ensure_identity();
        cfg.migrate_defaults();
        cfg.ensure_dirs();
        // 只有配置确实变化（首次生成/迁移/损坏重建/Clamp 等）才写盘：
        // 常规启动与第二实例只读加载都不应无条件改写 config.json。
        if original.as_ref() != Some(&cfg.to_value()) {
            cfg.save()?;
        }
        Ok(cfg)
    }

    /// 只读加载：不备份、不重建、不写盘（供第二实例唤回已有实例时使用）。
    pub fn load_read_only(data_dir: &Path) -> Result<Self> {
        let data_dir = resolve_path(data_dir);
        let path = data_dir.join("config.json");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败：{}", path.display()))?;
        let value: Value = serde_json::from_str(&text).context("解析配置失败")?;
        let mut cfg = Self::from_value(&value, &data_dir)?;
        cfg.ensure_identity();
        cfg.migrate_defaults();
        Ok(cfg)
    }

    fn load_with_original(data_dir: &Path) -> Result<(Self, Option<Value>)> {
        let data_dir = resolve_path(data_dir);
        let mut cfg = Self::new(data_dir.clone());
        let path = data_dir.join("config.json");
        let mut original = None;
        if path.exists() {
            // I/O 读取失败（杀软/备份短暂独占句柄、权限抖动、磁盘瞬时错误）绝不能当成
            // “配置损坏”改名并重建：那会把 cluster_secret、device_key 和全部共享配置洗掉。
            let text = std::fs::read_to_string(&path).with_context(|| {
                format!("读取配置失败（已保留原文件，未做任何改动）：{}", path.display())
            })?;
            let parsed = (|| -> Result<(Self, Value)> {
                let value: Value =
                    serde_json::from_str(&text).context("解析配置失败")?;
                let cfg = Self::from_value(&value, &data_dir)?;
                Ok((cfg, value))
            })();
            match parsed {
                Ok((loaded, value)) => {
                    cfg = loaded;
                    original = Some(value);
                }
                Err(_) => {
                    // 损坏的配置不应让服务彻底起不来：先可靠备份，再重建。
                    let stamp = now_ns();
                    let mut backup = data_dir.join(format!("config.json.broken.{stamp}"));
                    let mut counter = 1;
                    while backup.exists() {
                        backup = data_dir
                            .join(format!("config.json.broken.{stamp}.{counter}"));
                        counter += 1;
                    }
                    std::fs::rename(&path, &backup).with_context(|| {
                        format!(
                            "配置文件损坏且无法备份到 {}，已停止以免覆盖原文件",
                            backup.display()
                        )
                    })?;
                }
            }
        }
        Ok((cfg, original))
    }

    /// 配置版本迁移：只改仍停留在旧默认值的字段，用户手动调过的保持不动。
    pub(crate) fn migrate_defaults(&mut self) {
        if self.version < CONFIG_VERSION {
            // v1.0.2 及以前默认每 3 秒全量扫描，文件多时空闲磁盘/CPU 偏高。
            // 只有值仍是旧的 3 秒默认才升级到 10 秒。
            if (self.scan_interval - 3.0).abs() < 0.001 {
                self.scan_interval = 10.0;
            }
            self.version = CONFIG_VERSION;
        }
    }

    pub fn from_value(value: &Value, data_dir: &Path) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("配置必须是 JSON 对象"))?;
        let ignore_patterns = match obj.get("ignore_patterns") {
            Some(Value::Array(items)) => items.iter().map(value_to_string).collect(),
            Some(Value::Null) | None => {
                DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect()
            }
            // 单个字段类型不对只回退该字段默认值，不能因此把整份配置当损坏而重置设备身份。
            Some(_) => DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect(),
        };
        let mut peer_aliases = BTreeMap::new();
        if let Some(map) = obj.get("peer_aliases").and_then(|v| v.as_object()) {
            for (k, v) in map {
                peer_aliases.insert(k.clone(), value_to_string(v));
            }
        }
        let mut peer_keys = BTreeMap::new();
        if let Some(map) = obj.get("peer_keys").and_then(|v| v.as_object()) {
            for (k, v) in map {
                let key = value_to_string(v).trim().to_lowercase();
                if !k.is_empty() && k.len() <= 64 && !key.is_empty() && key.len() <= 256 {
                    peer_keys.insert(k.clone(), key);
                }
            }
        }
        let folders = match obj.get("folders") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| FolderConfig::from_value(item).ok())
                // 加载时也做基础校验（手改/导入配置可能带畸形条目）：
                // id 非空且路径安全（防穿越）、path 非空且为绝对路径。
                .filter(|f| {
                    !f.id.is_empty()
                        && validate_windows_relpath(&f.id).is_ok()
                        && !f.path.is_empty()
                        && Path::new(&f.path).is_absolute()
                })
                .collect(),
            Some(_) => Vec::new(),
            None => Vec::new(),
        };
        let share_offers = obj
            .get("share_offers")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(ShareOffer::from_value)
                    .take(64)
                    .collect()
            })
            .unwrap_or_default();
        let share_notices = obj
            .get("share_notices")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(ShareNotice::from_value)
                    .take(128)
                    .collect()
            })
            .unwrap_or_default();
        let mut extra = Map::new();
        for (key, val) in obj {
            if !KNOWN_KEYS.contains(&key.as_str()) {
                extra.insert(key.clone(), val.clone());
            }
        }
        Ok(Self {
            device_id: get_string(obj, "device_id", ""),
            device_name: get_string(obj, "device_name", ""),
            device_key: get_string(obj, "device_key", "").trim().to_lowercase(),
            peer_keys,
            cluster_secret: get_string(obj, "cluster_secret", ""),
            ui_token: get_string(obj, "ui_token", ""),
            sync_port: get_i64(obj, "sync_port", 8788).unwrap_or(8788),
            ui_port: get_i64(obj, "ui_port", 8787).unwrap_or(8787),
            ui_bind: get_string(obj, "ui_bind", "127.0.0.1"),
            theme: normalize_theme(&get_string(obj, "theme", "system")).to_string(),
            discovery_enabled: get_bool(obj, "discovery_enabled", true),
            multicast_group: get_string(obj, "multicast_group", "239.255.77.87"),
            multicast_port: get_i64(obj, "multicast_port", 8789).unwrap_or(8789),
            scan_interval: finite_or(get_f64(obj, "scan_interval", 10.0).unwrap_or(10.0), 10.0),
            max_concurrency: get_i64(obj, "max_concurrency", 3).unwrap_or(3),
            chunk_size: get_i64(obj, "chunk_size", 256 * 1024).unwrap_or(256 * 1024),
            ignore_patterns,
            max_file_size_mb: get_i64(obj, "max_file_size_mb", 0).unwrap_or(0),
            tombstone_days: get_i64(obj, "tombstone_days", 30).unwrap_or(30),
            trash_days: get_i64(obj, "trash_days", 30).unwrap_or(30),
            max_conflicts: get_i64(obj, "max_conflicts", 10).unwrap_or(10),
            manual_peers: get_string_list(obj, "manual_peers"),
            peer_aliases,
            update_enabled: get_bool(obj, "update_enabled", true),
            update_repo: get_string(obj, "update_repo", "realiven/lan-sync"),
            update_interval_hours: finite_or(
                get_f64(obj, "update_interval_hours", 6.0).unwrap_or(6.0),
                6.0,
            ),
            folders,
            share_offers,
            share_notices,
            version: get_i64(obj, "version", 1).unwrap_or(1),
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
            crate::util::atomic_replace_retry(&tmp, &self.config_path(), 4)?;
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
        if self.device_key.is_empty() {
            match crate::device_key::generate_private_hex() {
                Ok(key) => self.device_key = key,
                Err(err) => eprintln!("生成设备身份密钥失败：{err}"),
            }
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
        if !(1..=65535).contains(&self.multicast_port) {
            self.multicast_port = 8789;
        }
        // 同步端口与 Web 端口相同会争用同一端口，回落 Web 端口到默认 8787。
        if self.sync_port == self.ui_port {
            self.ui_port = if self.sync_port == 8787 { 8788 } else { 8787 };
        }
        if !self
            .ui_token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            self.ui_token = new_ui_token();
        }
        self.theme = normalize_theme(&self.theme).to_string();
        // 更新仓库配置自愈：空值/非法值（手改坏或旧配置）回落到官方仓库，
        // 避免检查更新一直报“配置无效”却没有设置入口可改。
        let update_repo = self.update_repo.trim().to_string();
        self.update_repo = if crate::updater::repo_is_valid(&update_repo) {
            update_repo
        } else {
            "realiven/lan-sync".to_string()
        };
        self.scan_interval = if self.scan_interval.is_finite() {
            self.scan_interval.clamp(1.0, 60.0)
        } else {
            10.0
        };
        self.max_concurrency = self.max_concurrency.clamp(1, 8);
        self.chunk_size = self.chunk_size.clamp(16 * 1024, 4 * 1024 * 1024);
        self.update_interval_hours = if self.update_interval_hours.is_finite() {
            self.update_interval_hours.clamp(1.0, 168.0)
        } else {
            6.0
        };
        // 数值范围保护：避免导入/手改配置里的超大值导致乘法溢出或 0 天误清墓碑/回收区。
        self.max_file_size_mb = self.max_file_size_mb.clamp(0, 1_048_576);
        if !(1..=3650).contains(&self.tombstone_days) {
            self.tombstone_days = 30;
        }
        if !(1..=3650).contains(&self.trash_days) {
            self.trash_days = 30;
        }
        if !(1..=1000).contains(&self.max_conflicts) {
            self.max_conflicts = 10;
        }
    }

    pub fn folder(&self, folder_id: &str) -> Option<&FolderConfig> {
        self.folders.iter().find(|f| f.id == folder_id)
    }

    pub fn folder_mut(&mut self, folder_id: &str) -> Option<&mut FolderConfig> {
        self.folders.iter_mut().find(|f| f.id == folder_id)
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
        let data_dir = resolve_path(&self.data_dir);
        if data_dir == resolved || data_dir.starts_with(&resolved) || resolved.starts_with(&data_dir) {
            return Err(anyhow!(
                "共享文件夹不能包含数据目录或位于数据目录内: {}",
                data_dir.display()
            ));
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
            pending: Vec::new(),
        };
        // 记录前先校验文件夹标识能安全进入路径（防 UI 传入异常值）。
        validate_windows_relpath(&folder.id).map_err(|err| anyhow!(err))?;
        self.folders.push(folder.clone());
        Ok(folder)
    }

    pub fn remove_folder(&mut self, folder_id: &str) -> bool {
        let before = self.folders.len();
        self.folders.retain(|f| f.id != folder_id);
        self.folders.len() != before
    }

    /// 给 UI 的视图：不含 ui_token（浏览器已持有），也不含 cluster_secret
    /// （一键配对后配对码由程序自动协商，界面无需查看或填写）。
    pub fn public_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("device_id".into(), self.device_id.clone().into());
        map.insert("device_name".into(), self.device_name.clone().into());
        map.insert("sync_port".into(), self.sync_port.into());
        map.insert("ui_port".into(), self.ui_port.into());
        map.insert("theme".into(), self.theme.clone().into());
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
        map.insert(
            "peer_aliases".into(),
            Value::Object(
                self.peer_aliases
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            ),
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
        // 轻量模式：关窗销毁 WebView2 释放常驻内存，缺省视为开启。
        map.insert(
            "lightweight_mode".into(),
            self.extra
                .get("lightweight_mode")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
                .into(),
        );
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
        Some(Value::String(s)) => {
            let t = s.trim().to_ascii_lowercase();
            !t.is_empty() && t != "0" && t != "false" && t != "no" && t != "off" && t != "n"
        },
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
    let value = match obj.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| anyhow!("配置项 {key} 不是数字"))?,
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| anyhow!("配置项 {key} 不是数字"))?,
        _ => return Err(anyhow!("配置项 {key} 不是数字")),
    };
    if !value.is_finite() {
        return Err(anyhow!("配置项 {key} 必须是有限数字"));
    }
    Ok(value)
}

/// 非有限浮点数（NaN/Infinity）回退默认值，避免绕过范围钳制。
fn finite_or(value: f64, default: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        default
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
    fn public_dict_hides_token_and_exposes_aliases() {
        let dir = crate::testutil::test_dir("config-public");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::new(dir.clone());
        cfg.ensure_identity();
        cfg.peer_aliases.insert("peer-abc".into(), "客厅电脑".into());
        let dict = cfg.public_dict();
        // ui_token 和 cluster_secret 都不下发到页面；其余可写字段都要在。
        assert!(dict.get("ui_token").is_none());
        assert!(dict.get("cluster_secret").is_none());
        assert!(dict.get("ignore_patterns").is_some());
        assert_eq!(dict.get("theme").and_then(|v| v.as_str()), Some("system"));
        assert_eq!(
            dict.get("peer_aliases")
                .and_then(|v| v.get("peer-abc"))
                .and_then(|v| v.as_str()),
            Some("客厅电脑")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_defaults_and_normalizes() {
        let dir = crate::testutil::test_dir("config-theme");
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::new(dir.clone());
        assert_eq!(cfg.theme, "system");
        // 手改配置里的未知/大小写值要能安全回退。
        for (raw, want) in [("DARK", "dark"), (" light ", "light"), ("blue", "system")] {
            let value = serde_json::json!({ "theme": raw, "folders": [] });
            let parsed = Config::from_value(&value, &dir).unwrap();
            assert_eq!(parsed.theme, want, "raw={raw}");
        }
        std::fs::write(
            dir.join("config.json"),
            r#"{"device_id":"abc","theme":"dark","folders":[]}"#,
        )
        .unwrap();
        let loaded = Config::load(&dir).unwrap();
        assert_eq!(loaded.theme, "dark");
        assert_eq!(
            Config::load(&dir).unwrap().public_dict()["theme"],
            "dark"
        );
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
    fn config_read_io_error_does_not_rename_or_rebuild_config() {
        let dir = crate::testutil::test_dir("config-io-error");
        std::fs::create_dir_all(dir.join("config.json")).unwrap();
        // 用同名目录制造稳定的 I/O 读取失败（区别于 JSON 语法损坏）。
        assert!(Config::load(&dir).is_err(), "I/O 读取失败必须直接报错");
        assert!(dir.join("config.json").is_dir(), "原路径不能被移走或覆盖");
        let broken = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("config.json.broken."));
        assert!(!broken, "读取失败不能生成 .broken 备份");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_add_rejects_data_dir_overlap() {
        let dir = crate::testutil::test_dir("config-data-overlap");
        let data = dir.join("data");
        let inside = data.join("sub");
        let parent = dir.clone();
        std::fs::create_dir_all(&inside).unwrap();
        let mut cfg = Config::new(data.clone());
        cfg.ensure_identity();
        assert!(cfg.add_folder(&inside.to_string_lossy(), None, None).is_err());
        assert!(cfg.add_folder(&parent.to_string_lossy(), None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_add_rejects_overlap() {
        let dir = crate::testutil::test_dir("config-folders");
        let shared = dir.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        cfg.add_folder(&shared.to_string_lossy(), None, None)
            .unwrap();
        assert!(cfg
            .add_folder(&shared.join("sub").to_string_lossy(), None, None)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_empty_ignore_patterns_are_kept() {
        let dir = crate::testutil::test_dir("config-ignore-empty");
        std::fs::create_dir_all(&dir).unwrap();
        // 缺省/显式为 null 时才用默认规则；用户明确写成 [] 表示“不忽略任何文件”，
        // 不能在重新加载配置时被默默覆盖回默认值。
        let missing = Config::from_value(&serde_json::json!({"folders": []}), &dir).unwrap();
        assert_eq!(missing.ignore_patterns.len(), DEFAULT_IGNORE.len());
        let null_value =
            Config::from_value(&serde_json::json!({"ignore_patterns": null, "folders": []}), &dir)
                .unwrap();
        assert_eq!(null_value.ignore_patterns.len(), DEFAULT_IGNORE.len());
        let empty =
            Config::from_value(&serde_json::json!({"ignore_patterns": [], "folders": []}), &dir)
                .unwrap();
        assert!(empty.ignore_patterns.is_empty());
        // 字段类型写错（如字符串而非数组）时容错回退默认忽略规则，不让整个配置加载失败。
        let malformed = Config::from_value(
            &serde_json::json!({"ignore_patterns": "*.tmp", "folders": []}),
            &dir,
        )
        .unwrap();
        assert_eq!(malformed.ignore_patterns.len(), DEFAULT_IGNORE.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_file_size_is_clamped_not_reset() {
        let dir = crate::testutil::test_dir("config-max-size");
        std::fs::create_dir_all(&dir).unwrap();
        let mut huge = Config::from_value(
            &serde_json::json!({"folders": [], "max_file_size_mb": 2_000_000}),
            &dir,
        )
        .unwrap();
        huge.ensure_identity();
        assert_eq!(huge.max_file_size_mb, 1_048_576);
        let mut negative = Config::from_value(
            &serde_json::json!({"folders": [], "max_file_size_mb": -5}),
            &dir,
        )
        .unwrap();
        negative.ensure_identity();
        assert_eq!(negative.max_file_size_mb, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_add_rejects_invalid_folder_id() {
        if !cfg!(windows) {
            return;
        }
        let dir = crate::testutil::test_dir("config-bad-folder-id");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let mut cfg = Config::new(dir.join("data"));
        cfg.ensure_identity();
        let err = cfg
            .add_folder(&shared.to_string_lossy(), None, Some("CON"))
            .unwrap_err();
        assert!(err.to_string().contains("保留名"), "{err}");
        assert!(cfg.folders.is_empty(), "校验失败不能把文件夹写进配置");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_authorization_is_deny_by_default() {
        let mut folder = FolderConfig {
            id: "shared".to_string(),
            path: "C:\\shared".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: vec!["peer-b".to_string()],
        };
        assert!(!folder.allows("peer-b"), "待接受不等于已授权");
        assert!(!folder.allows("peer-c"));
        assert!(!folder.allows(""));
        folder.peers.push("peer-b".to_string());
        assert!(folder.allows("peer-b"));
        assert!(!folder.allows("peer-c"));
    }

    #[test]
    fn invite_accept_requires_pending() {
        let mut folder = FolderConfig {
            id: "shared".to_string(),
            path: "C:\\shared".to_string(),
            name: "shared".to_string(),
            enabled: true,
            peers: Vec::new(),
            pending: vec!["peer-b".to_string()],
        };
        assert!(!folder.confirm_invite("peer-c"), "未邀请的设备不能自授权");
        assert!(!folder.allows("peer-c"));
        assert!(folder.confirm_invite("peer-b"));
        assert!(folder.allows("peer-b"));
        assert!(folder.pending.is_empty());
        assert!(!folder.confirm_invite("peer-b"), "重复确认不生效");
    }

    #[test]
    fn share_config_roundtrip() {
        let value = serde_json::json!({
            "folders": [{
                "id": "shared",
                "path": "C:\\shared",
                "name": "共享",
                "enabled": true,
                "peers": ["peer-b"],
                "pending": ["peer-c"]
            }],
            "share_offers": [{
                "folder_id": "shared",
                "name": "共享",
                "peer_id": "peer-b",
                "peer_name": "B",
                "created_at": 12.0
            }],
            "share_notices": [{
                "folder_id": "shared",
                "peer_id": "peer-c",
                "kind": "accept"
            }]
        });
        let cfg = Config::from_value(&value, Path::new("C:\\data")).unwrap();
        assert_eq!(cfg.folders[0].pending, vec!["peer-c".to_string()]);
        assert_eq!(cfg.share_offers.len(), 1);
        assert_eq!(cfg.share_offers[0].peer_id, "peer-b");
        assert_eq!(cfg.share_notices.len(), 1);
        assert_eq!(cfg.share_notices[0].kind, "accept");

        let back = cfg.to_value();
        assert_eq!(back["folders"][0]["pending"][0], "peer-c");
        assert_eq!(back["share_offers"][0]["folder_id"], "shared");
        assert_eq!(back["share_notices"][0]["kind"], "accept");
    }

    #[test]
    fn get_bool_parses_common_false_strings() {
        let mut m = serde_json::Map::new();
        for s in ["false", "FALSE", "0", "no", "off", "False ", " n "] {
            m.insert("k".into(), serde_json::Value::String(s.into()));
            assert!(!get_bool(&m, "k", true), "应为 false: {s:?}");
        }
        for s in ["true", "1", "yes", "on"] {
            m.insert("k".into(), serde_json::Value::String(s.into()));
            assert!(get_bool(&m, "k", false), "应为 true: {s:?}");
        }
    }
}
