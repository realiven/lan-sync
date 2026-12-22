//! 通用耗时任务进度。
//!
//! 文件同步走 `progress.rs` 的条目级模型；这里给「检查更新 / 扫描 / 清空回收区 /
//! 导出日志 / 导入配置」这类一次性的非瞬间操作用：一个任务一条记录，带阶段、
//! 百分比、逐条明细，通过事件总线以 `task` 事件推给前端统一进度浮层。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::progress::EventBus;
use crate::util::now_secs;

/// 已结束任务在界面上保留 30 秒，让用户看清「完成了」而不是进度条突然消失。
const KEEP_DONE_SECONDS: f64 = 30.0;
/// 明细条数上限，防止长时间任务把事件撑大。
const MAX_DETAILS: usize = 80;

#[derive(Clone, Debug)]
struct Task {
    id: String,
    name: String,
    phase: String,
    percent: f64,
    detail: String,
    details: Vec<String>,
    state: String,
    error: String,
    started_at: f64,
    finished_at: f64,
}

impl Task {
    fn public(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "phase": self.phase,
            "percent": self.percent,
            "detail": self.detail,
            "details": self.details,
            "state": self.state,
            "error": self.error,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
        })
    }
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    tasks: HashMap<String, Task>,
    order: Vec<String>,
}

/// 任务进度管理器：任务开始即发布事件，之后每次阶段/百分比/明细变化都实时推送。
pub struct TaskManager {
    inner: Mutex<Inner>,
    bus: Arc<EventBus>,
}

impl TaskManager {
    pub fn new(bus: Arc<EventBus>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            bus,
        }
    }

    /// 开始一个任务，返回任务 id（调用方用它更新进度）。
    pub fn begin(&self, name: &str, phase: &str) -> String {
        let now = now_secs();
        let mut inner = self.inner.lock().unwrap();
        inner.next_id += 1;
        let id = format!("t{}", inner.next_id);
        inner.tasks.insert(
            id.clone(),
            Task {
                id: id.clone(),
                name: name.to_string(),
                phase: phase.to_string(),
                percent: 0.0,
                detail: String::new(),
                details: Vec::new(),
                state: "running".to_string(),
                error: String::new(),
                started_at: now,
                finished_at: 0.0,
            },
        );
        inner.order.push(id.clone());
        if inner.order.len() > 20 {
            inner.order.remove(0);
        }
        let value = inner.tasks[&id].public();
        drop(inner);
        self.publish(value);
        id
    }

    /// 更新阶段、百分比与当前明细；明细去重后追加到列表。
    pub fn set(&self, id: &str, phase: &str, percent: f64, detail: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(task) = inner.tasks.get_mut(id) else {
            return;
        };
        if !phase.is_empty() {
            task.phase = phase.to_string();
        }
        task.percent = percent.max(0.0).min(100.0);
        if !detail.is_empty() {
            task.detail = detail.to_string();
            push_detail(&mut task.details, detail);
        }
        let value = task.public();
        drop(inner);
        self.publish(value);
    }

    /// 只追加提示，不改百分比（测速、换源这类没有字节进度的阶段）。
    pub fn note(&self, id: &str, detail: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(task) = inner.tasks.get_mut(id) else {
            return;
        };
        if !detail.is_empty() {
            task.detail = detail.to_string();
            push_detail(&mut task.details, detail);
        }
        let value = task.public();
        drop(inner);
        self.publish(value);
    }

    /// 结束任务：无错误置 done（百分比拉满），有错误置 failed 并停在失败态。
    pub fn finish(&self, id: &str, error: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(task) = inner.tasks.get_mut(id) else {
            return;
        };
        task.state = if error.is_empty() { "done" } else { "failed" }.to_string();
        task.error = error.to_string();
        if error.is_empty() {
            task.percent = 100.0;
        }
        task.finished_at = now_secs();
        if !error.is_empty() {
            push_detail(&mut task.details, &format!("✗ {error}"));
        }
        let value = task.public();
        drop(inner);
        self.publish(value);
    }

    /// 当前活动任务 + 最近结束任务的快照，供 `/api/state` 与首屏渲染。
    pub fn snapshot(&self) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        inner
            .order
            .iter()
            .filter_map(|id| inner.tasks.get(id).map(|task| task.public()))
            .collect()
    }

    /// 由 ticker 每 0.25s 调用：清理超过保留期的已结束任务。
    pub fn tick(&self) {
        let now = now_secs();
        let mut inner = self.inner.lock().unwrap();
        let mut removed = Vec::new();
        for (id, task) in inner.tasks.iter() {
            if task.state != "running"
                && task.finished_at > 0.0
                && now - task.finished_at > KEEP_DONE_SECONDS
            {
                removed.push(id.clone());
            }
        }
        for id in removed {
            inner.tasks.remove(&id);
            inner.order.retain(|x| x != &id);
        }
    }

    fn publish(&self, task: Value) {
        self.bus.publish(json!({"type": "task", "task": task}));
    }
}

fn push_detail(details: &mut Vec<String>, detail: &str) {
    if !details.iter().any(|item| item == detail) {
        details.push(detail.to_string());
        if details.len() > MAX_DETAILS {
            details.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_lifecycle_and_events() {
        let bus = Arc::new(EventBus::new());
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        bus.subscribe(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let tasks = TaskManager::new(bus);

        let id = tasks.begin("清空回收区", "正在统计条目");
        assert_eq!(tasks.snapshot()[0]["state"], "running");

        tasks.set(&id, "正在删除文件", 50.0, "已删除 5/10");
        {
            let snap = tasks.snapshot();
            assert_eq!(snap[0]["percent"], 50.0);
            assert_eq!(snap[0]["phase"], "正在删除文件");
            assert_eq!(snap[0]["details"][0], "已删除 5/10");
        }

        tasks.note(&id, "正在清理空目录");
        assert_eq!(tasks.snapshot()[0]["percent"], 50.0);

        tasks.finish(&id, "");
        {
            let snap = tasks.snapshot();
            assert_eq!(snap[0]["state"], "done");
            assert_eq!(snap[0]["percent"], 100.0);
        }

        let events = seen.lock().unwrap();
        assert!(events.iter().any(|e| e["type"] == "task"));
        assert!(events.len() >= 4);
    }

    #[test]
    fn failed_task_keeps_error_and_percent() {
        let bus = Arc::new(EventBus::new());
        let tasks = TaskManager::new(bus);
        let id = tasks.begin("导入配置", "正在读取文件");
        tasks.set(&id, "正在解析", 40.0, "读取 40%");
        tasks.finish(&id, "文件格式错误");
        let snap = tasks.snapshot();
        assert_eq!(snap[0]["state"], "failed");
        assert_eq!(snap[0]["error"], "文件格式错误");
        assert_eq!(snap[0]["percent"], 40.0);
    }
}
