//! 固定大小工作线程池。
//!
//! 同步会话里 push/pull/delete 的收尾以前每来一条消息就新建一个线程，
//! 1000 个小文件会制造上千次线程创建/销毁。这里改成会话内固定线程池：
//! 线程一次创建、任务排队执行、会话结束时随 Drop 收敛。

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct WorkerPool {
    sender: Mutex<Option<mpsc::Sender<Job>>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerPool {
    pub fn new(name: &str, threads: usize) -> Self {
        let threads = threads.clamp(1, 16);
        let (sender, receiver) = mpsc::channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut handles = Vec::with_capacity(threads);
        for index in 0..threads {
            let receiver = Arc::clone(&receiver);
            let handle = std::thread::Builder::new()
                .name(format!("{name}-{index}"))
                .spawn(move || loop {
                    // 只在取任务时短暂持锁，任务执行期间不占锁。
                    let job = receiver.lock().unwrap().recv();
                    match job {
                        Ok(job) => {
                            // 单个任务 panic 不应永久杀死 worker：否则池子会越跑越慢直至停摆。
                            // 锁守卫在上一句取任务后已释放，这里捕获 panic 不影响队列锁。
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        }
                        Err(_) => break,
                    }
                });
            if let Ok(handle) = handle {
                handles.push(handle);
            }
        }
        Self {
            sender: Mutex::new(Some(sender)),
            handles: Mutex::new(handles),
        }
    }

    pub fn spawn<F>(&self, job: F)
    where
        F: FnOnce() + Send + 'static,
    {
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            let _ = sender.send(Box::new(job));
        }
    }

    pub fn threads(&self) -> usize {
        self.handles.lock().unwrap().len()
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        // 关闭入口，阻塞在 recv 的线程拿不到任务后自行退出，再统一 join。
        let _ = self.sender.lock().unwrap().take();
        let handles: Vec<JoinHandle<()>> = self.handles.lock().unwrap().drain(..).collect();
        // 最后一个 Arc<SyncSession> 可能在池内工作线程里释放（例如长传输
        // 收尾时读线程和 ping 线程都已退出），此时 join 自己会死锁/panic。
        let current = std::thread::current().id();
        for handle in handles {
            if handle.thread().id() == current {
                continue;
            }
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn runs_all_jobs_and_shuts_down() {
        let pool = WorkerPool::new("pool-test", 3);
        let done = Arc::new(AtomicUsize::new(0));
        for _ in 0..50 {
            let done = Arc::clone(&done);
            pool.spawn(move || {
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        let mut waited = 0;
        while done.load(Ordering::Relaxed) < 50 && waited < 500 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert_eq!(done.load(Ordering::Relaxed), 50);
        assert!(pool.threads() >= 1);
        // Drop 会关闭通道并 join 所有线程；能返回即说明没有泄漏。
        drop(pool);
    }

    #[test]
    fn single_worker_survives_panicking_job() {
        // 只有 1 个 worker：如果任务 panic 没被捕获，worker 会死，后续任务永远完不成。
        let pool = WorkerPool::new("pool-panic-one", 1);
        pool.spawn(|| panic!("模拟单个任务 panic"));
        let done = Arc::new(AtomicUsize::new(0));
        for _ in 0..5 {
            let done = Arc::clone(&done);
            pool.spawn(move || {
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        let mut waited = 0;
        while done.load(Ordering::Relaxed) < 5 && waited < 200 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert_eq!(done.load(Ordering::Relaxed), 5, "panic 后唯一 worker 必须继续干活");
    }
}
