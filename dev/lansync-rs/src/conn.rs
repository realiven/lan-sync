//! 活跃同步连接注册表：停机时设置取消令牌并 shutdown 所有已建立的 socket。
//!
//! Windows 上 Winsock 的 `shutdown()` 不能可靠唤醒阻塞在 `recv` 的线程，
//! 因此 FrameReader 同时挂载取消令牌，用短轮询超时（200ms）检查停机信号，
//! 保证退出不会被最长 240 秒的会话读超时拖住。

use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub struct ConnectionRegistry {
    next: AtomicU64,
    streams: Mutex<HashMap<u64, TcpStream>>,
    cancel: Arc<AtomicBool>,
}

impl Default for ConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionRegistry {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(0),
            streams: Mutex::new(HashMap::new()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// 登记一条连接（保存句柄副本）。返回的 id 用于会话结束时注销。
    pub fn register(&self, stream: &TcpStream) -> Option<u64> {
        let clone = stream.try_clone().ok()?;
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        // 极端情况下（调用方遗漏注销）也不让表无限增长；只淘汰最旧的一条，
        // 不能清空整张表——那样所有已登记连接都会失去停机时的 shutdown 兜底。
        if streams.len() >= 256 {
            if let Some(oldest) = streams.keys().min().copied() {
                streams.remove(&oldest);
            }
        }
        streams.insert(id, clone);
        Some(id)
    }

    pub fn unregister(&self, id: u64) {
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams.remove(&id);
    }

    /// 通知所有连接取消并关闭 socket；阻塞中的读循环会在一个轮询周期内退出。
    pub fn shutdown_all(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let streams: Vec<TcpStream> = {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, stream)| stream).collect()
        };
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn len(&self) -> usize {
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

/// 作用域守卫：离开作用域自动从注册表注销。
pub struct ConnectionGuard {
    registry: Option<Arc<ConnectionRegistry>>,
    id: Option<u64>,
}

impl ConnectionGuard {
    pub fn new(registry: Arc<ConnectionRegistry>, id: Option<u64>) -> Self {
        Self { registry: Some(registry), id }
    }

    /// 挂给 FrameReader 的取消令牌（停机时置 true）。
    pub fn cancel_token(&self) -> Option<Arc<AtomicBool>> {
        self.registry.as_ref().map(|r| r.cancel_token())
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let (Some(registry), Some(id)) = (self.registry.take(), self.id.take()) {
            registry.unregister(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    #[test]
    fn shutdown_all_unblocks_blocked_frame_reader() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // 保持连接打开、不发送任何数据，模拟对端卡死。
            std::thread::sleep(Duration::from_secs(3));
            drop(stream);
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let registry = Arc::new(ConnectionRegistry::new());
        let id = registry.register(&stream).expect("注册连接");
        assert_eq!(registry.len(), 1);
        let guard = ConnectionGuard::new(Arc::clone(&registry), Some(id));
        let token = guard.cancel_token().unwrap();
        let mut reader = crate::protocol::FrameReader::new(stream.try_clone().unwrap()).unwrap();
        reader.set_cancel_token(token);
        // 默认读超时是 240 秒，靠取消令牌必须在 1 秒内返回。
        let handle = std::thread::spawn(move || reader.read_frame());
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        registry.shutdown_all();
        let result = handle.join().unwrap();
        assert!(result.is_err(), "取消后读帧必须返回错误");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "取消后读线程应在一个轮询周期内返回，实际 {:?}",
            started.elapsed()
        );
        drop(guard);
        assert_eq!(registry.len(), 0);
        drop(stream);
        let _ = server.join();
    }

    #[test]
    fn registry_caps_without_dropping_all_connections() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            drop(stream);
        });
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let registry = ConnectionRegistry::new();
        let mut ids = Vec::new();
        for _ in 0..300 {
            ids.push(registry.register(&stream).unwrap());
        }
        assert_eq!(registry.len(), 256);
        // 淘汰最旧的一条，其余 255 条仍在册，停机时仍会被 shutdown_all 关闭。
        registry.unregister(ids[0]);
        assert_eq!(registry.len(), 256, "被淘汰的最旧连接不应仍在册");
        registry.unregister(*ids.last().unwrap());
        assert_eq!(registry.len(), 255, "最新连接必须保留在册");
        drop(stream);
        let _ = server.join();
    }
}
