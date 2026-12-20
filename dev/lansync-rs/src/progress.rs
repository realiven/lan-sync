//! 实时进度模型与事件总线。
//!
//! 每个条目有独立状态机，聚合条由活动条目推导，而不是维护容易失真的全局计数器。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::util::now_secs;

pub const ACTIVE_STATES: &[&str] = &["queued", "hashing", "transferring", "verifying"];
pub const TERMINAL_STATES: &[&str] = &["done", "conflict", "skipped", "failed", "blocked"];

pub type Handler = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Default)]
struct BusInner {
    next_id: u64,
    subs: Vec<(u64, Handler)>,
}

#[derive(Default)]
pub struct EventBus {
    inner: Mutex<BusInner>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self, handler: Handler) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        inner.next_id += 1;
        let id = inner.next_id;
        inner.subs.push((id, handler));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.inner.lock().unwrap().subs.retain(|(sub_id, _)| *sub_id != id);
    }

    pub fn publish(&self, event: Value) {
        let handlers: Vec<Handler> = self
            .inner
            .lock()
            .unwrap()
            .subs
            .iter()
            .map(|(_, handler)| handler.clone())
            .collect();
        for handler in handlers {
            // 单个订阅者异常不能影响其他订阅者（Rust 里只能靠不 panic；
            // 上层回调约定自行捕获错误）。
            handler(event.clone());
        }
    }
}

#[derive(Clone, Debug)]
struct Item {
    key: String,
    folder_id: String,
    folder_name: String,
    relpath: String,
    direction: String,
    peer_id: String,
    peer_name: String,
    size: i64,
    done: i64,
    status: String,
    error: String,
    started_at: f64,
    updated_at: f64,
    finished_at: f64,
    speed: f64,
    last_done: i64,
    last_t: f64,
}

impl Item {
    fn public(&self) -> Value {
        json!({
            "key": self.key,
            "folder_id": self.folder_id,
            "folder_name": self.folder_name,
            "relpath": self.relpath,
            "direction": self.direction,
            "peer_id": self.peer_id,
            "peer_name": self.peer_name,
            "size": self.size,
            "done": self.done,
            "status": self.status,
            "error": self.error,
            "speed": round(self.speed, 1),
            "started_at": self.started_at,
            "updated_at": self.updated_at,
        })
    }
}

#[derive(Default)]
struct Inner {
    items: HashMap<String, Item>,
    dirty: HashSet<String>,
    removed: HashSet<String>,
    last_stats: Option<Value>,
}

pub struct ItemManager {
    inner: Mutex<Inner>,
    bus: Arc<EventBus>,
    keep_done_seconds: f64,
}

impl ItemManager {
    pub fn new(bus: Arc<EventBus>) -> Self {
        // 已完成条目保留 30 分钟：太短会在界面里看到数字持续往下掉、
        // 列表突然清空（首次大批量同步时尤其明显）。内存代价可忽略，
        // 重启后仍会清空。
        Self::with_keep(bus, 1800.0)
    }

    pub fn with_keep(bus: Arc<EventBus>, keep_done_seconds: f64) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            bus,
            keep_done_seconds,
        }
    }

    pub fn begin(
        &self,
        folder_id: &str,
        folder_name: &str,
        relpath: &str,
        direction: &str,
        peer_id: &str,
        peer_name: &str,
        size: i64,
    ) -> String {
        let key = format!("{folder_id}\0{relpath}\0{direction}\0{peer_id}");
        let now = now_secs();
        let mut inner = self.inner.lock().unwrap();
        if let Some(existing) = inner.items.get_mut(&key) {
            existing.size = size.max(0);
            existing.done = 0;
            existing.status = "queued".to_string();
            existing.error.clear();
            existing.started_at = now;
            existing.updated_at = now;
            existing.finished_at = 0.0;
            existing.speed = 0.0;
            existing.last_done = 0;
            existing.last_t = now;
        } else {
            inner.items.insert(
                key.clone(),
                Item {
                    key: key.clone(),
                    folder_id: folder_id.to_string(),
                    folder_name: folder_name.to_string(),
                    relpath: relpath.to_string(),
                    direction: direction.to_string(),
                    peer_id: peer_id.to_string(),
                    peer_name: peer_name.to_string(),
                    size: size.max(0),
                    done: 0,
                    status: "queued".to_string(),
                    error: String::new(),
                    started_at: now,
                    updated_at: now,
                    finished_at: 0.0,
                    speed: 0.0,
                    last_done: 0,
                    last_t: now,
                },
            );
        }
        inner.dirty.insert(key.clone());
        key
    }

    pub fn set_size(&self, key: &str, size: i64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(item) = inner.items.get_mut(key) {
            item.size = size.max(0);
            item.updated_at = now_secs();
            inner.dirty.insert(key.to_string());
        }
    }

    pub fn status(&self, key: &str, status: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(item) = inner.items.get_mut(key) {
            if item.status == status {
                return;
            }
            item.status = status.to_string();
            item.updated_at = now_secs();
            inner.dirty.insert(key.to_string());
        }
    }

    pub fn advance(&self, key: &str, done: i64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(item) = inner.items.get_mut(key) {
            item.done = item.done.max(done.min(item.size));
            item.updated_at = now_secs();
            inner.dirty.insert(key.to_string());
        }
    }

    pub fn finish(&self, key: &str, status: &str, error: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(item) = inner.items.get_mut(key) {
            item.status = status.to_string();
            item.error = error.to_string();
            if status == "done" {
                item.done = item.size;
            }
            item.finished_at = now_secs();
            item.updated_at = item.finished_at;
            item.speed = 0.0;
            inner.dirty.insert(key.to_string());
        }
    }

    pub fn fail(&self, key: &str, error: &str) {
        self.finish(key, "failed", error);
    }

    pub fn fail_status(&self, key: &str, error: &str, status: &str) {
        self.finish(key, status, error);
    }

    /// 仅在条目仍处于活动状态时标记失败；已有终态的条目不受影响。
    /// 供 RAII 守卫在函数提前返回/`?` 报错时兜底，避免进度条目永远卡在“同步中”。
    pub fn fail_if_active(&self, key: &str, error: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(item) = inner.items.get_mut(key) else {
            return false;
        };
        if !ACTIVE_STATES.contains(&item.status.as_str()) {
            return false;
        }
        item.status = "failed".to_string();
        item.error = error.to_string();
        item.finished_at = now_secs();
        item.updated_at = item.finished_at;
        item.speed = 0.0;
        inner.dirty.insert(key.to_string());
        true
    }

    pub fn snapshot(&self) -> Vec<Value> {
        self.inner
            .lock()
            .unwrap()
            .items
            .values()
            .map(|item| item.public())
            .collect()
    }

    pub fn stats(&self) -> Value {
        self.inner.lock().unwrap().stats()
    }

    pub fn folder_activity(&self) -> HashMap<String, (i64, i64, i64)> {
        let inner = self.inner.lock().unwrap();
        let mut out: HashMap<String, (i64, i64, i64)> = HashMap::new();
        for item in inner.items.values() {
            if !ACTIVE_STATES.contains(&item.status.as_str()) {
                continue;
            }
            let entry = out.entry(item.folder_id.clone()).or_insert((0, 0, 0));
            entry.0 += 1;
            entry.1 += item.size;
            entry.2 += item.done;
        }
        out
    }

    /// 由 ticker 每 0.25s 调用：更新速度、清理过期终态、推送事件。
    pub fn tick(&self) {
        let now = now_secs();
        let mut inner = self.inner.lock().unwrap();
        let mut speed_dirty: Vec<String> = Vec::new();
        let mut remove_keys: Vec<String> = Vec::new();
        for (key, item) in inner.items.iter_mut() {
            if item.status == "transferring" {
                let dt = (now - item.last_t).max(1e-6);
                let instant = (item.done - item.last_done).max(0) as f64 / dt;
                item.speed = if item.speed == 0.0 {
                    instant
                } else {
                    item.speed * 0.7 + instant * 0.3
                };
                item.last_t = now;
                item.last_done = item.done;
                if item.speed > 0.0 {
                    speed_dirty.push(key.clone());
                }
            }
            if TERMINAL_STATES.contains(&item.status.as_str())
                && item.finished_at > 0.0
                && now - item.finished_at > self.keep_done_seconds
            {
                remove_keys.push(key.clone());
            }
        }
        for key in speed_dirty {
            inner.dirty.insert(key);
        }
        for key in remove_keys {
            inner.items.remove(&key);
            inner.dirty.remove(&key);
            inner.removed.insert(key);
        }

        let dirty_keys: Vec<String> = inner.dirty.drain().collect();
        let mut dirty_payload = Vec::new();
        for key in dirty_keys {
            if let Some(item) = inner.items.get(&key) {
                dirty_payload.push(item.public());
            }
        }
        let removed: Vec<String> = inner.removed.drain().collect();
        let stats = inner.stats();
        let stats_changed = inner.last_stats.as_ref() != Some(&stats);
        if stats_changed {
            inner.last_stats = Some(stats.clone());
        }
        drop(inner);

        if !dirty_payload.is_empty() {
            self.bus
                .publish(json!({"type": "items", "items": dirty_payload}));
        }
        if !removed.is_empty() {
            self.bus
                .publish(json!({"type": "items_remove", "keys": removed}));
        }
        if stats_changed {
            self.bus.publish(json!({"type": "stats", "stats": stats}));
        }
    }
}

impl Inner {
    fn stats(&self) -> Value {
        let mut active = 0i64;
        let mut total = 0i64;
        let mut done = 0i64;
        let mut speed = 0.0f64;
        let mut counts: HashMap<String, i64> = HashMap::new();
        for item in self.items.values() {
            *counts.entry(item.status.clone()).or_insert(0) += 1;
            if ACTIVE_STATES.contains(&item.status.as_str()) {
                active += 1;
                total += item.size;
                done += item.done;
            }
            if item.status == "transferring" {
                speed += item.speed;
            }
        }
        let remaining = (total - done).max(0);
        let percent = if total <= 0 {
            if active == 0 {
                100.0
            } else {
                0.0
            }
        } else {
            round(done as f64 * 100.0 / total as f64, 2)
        };
        let eta = if speed > 1.0 && remaining > 0 {
            json!(remaining as f64 / speed)
        } else {
            Value::Null
        };
        json!({
            "active": active,
            "total_bytes": total,
            "done_bytes": done,
            "remaining_bytes": remaining,
            "speed": round(speed, 1),
            "percent": percent,
            "eta": eta,
            "counts": counts,
            "items": self.items.len(),
        })
    }
}

fn round(value: f64, digits: u32) -> f64 {
    let factor = 10f64.powi(digits as i32);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lifecycle() {
        let bus = Arc::new(EventBus::new());
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        bus.subscribe(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let items = ItemManager::new(bus.clone());
        let key = items.begin("f", "folder", "a.txt", "up", "peer", "B", 100);
        items.status(&key, "transferring");
        items.advance(&key, 50);
        let stats = items.stats();
        assert_eq!(stats["active"], 1);
        assert_eq!(stats["done_bytes"], 50);
        assert_eq!(stats["percent"], 50.0);
        items.finish(&key, "done", "");
        assert_eq!(items.snapshot()[0]["done"], 100);
        items.tick();
        assert!(!seen.lock().unwrap().is_empty());
    }

    #[test]
    fn terminal_items_are_removed() {
        let bus = Arc::new(EventBus::new());
        let items = ItemManager::with_keep(bus, 0.0);
        let key = items.begin("f", "folder", "a.txt", "up", "peer", "B", 1);
        items.finish(&key, "done", "");
        std::thread::sleep(std::time::Duration::from_millis(5));
        items.tick();
        assert!(items.snapshot().is_empty());
    }
}