//! 内存守护：照 ITM 的成熟做法，空闲时把工作集还给系统。
//!
//! 每 5 分钟看一次：连续空闲超过 15 分钟且工作集超过 200MB 时，
//! 让 Windows 把暂时不用的页换出去；每 6 小时记一条运行内存日志。
//! 只整理「工作集」，不动正在用的数据；用户回来点一下会按需换入，
//! 不会丢状态、不会影响正在进行的同步。
//!
//! 空闲判据：LanSync 没有独立的 idle_secs，用「连续多次采样都没有活跃同步项」
//! 近似（每次检查间隔 5 分钟，累计 3 次即 15 分钟）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const IDLE_SAMPLES: u32 = 3; // 3 × 5 分钟 = 15 分钟
const TRIM_THRESHOLD_MB: usize = 200;
const REPORT_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// 进程内只启动一个内存守护线程：普通窗口、Windows 服务、headless 三个入口都会调用。
static STARTED: AtomicBool = AtomicBool::new(false);

fn try_claim_start(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::SeqCst)
}

/// 启动内存守护后台线程（幂等：重复调用不会起多个守护线程）。
pub fn start(host: Arc<crate::orchestrator::Orchestrator>) {
    if !try_claim_start(&STARTED) {
        return;
    }
    let spawn = std::thread::Builder::new()
        .name("lansync-memguard".into())
        .spawn(move || {
        let idle_samples: AtomicU32 = AtomicU32::new(0);
        let mut last_report = Instant::now();
        loop {
            std::thread::sleep(CHECK_INTERVAL);
            if host.should_quit() || host.is_stopped() {
                break;
            }
            // 无活跃同步项视为空闲
            let active = host
                .snapshot()
                .get("stats")
                .and_then(|s| s.get("active"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if active == 0 {
                idle_samples.fetch_add(1, Ordering::Relaxed);
            } else {
                idle_samples.store(0, Ordering::Relaxed);
            }

            #[cfg(windows)]
            if idle_samples.load(Ordering::Relaxed) >= IDLE_SAMPLES {
                if let Some((ws, _)) = memory_snapshot() {
                    if ws / (1024 * 1024) >= TRIM_THRESHOLD_MB {
                        if let Some((before, after)) = trim_working_set() {
                            crate::logging::info(
                                "lansync.memguard",
                                &format!(
                                    "空闲整理内存：工作集 {} MB → {} MB",
                                    before / (1024 * 1024),
                                    after / (1024 * 1024)
                                ),
                            );
                        }
                    }
                }
            }

            if last_report.elapsed() >= REPORT_INTERVAL {
                #[cfg(windows)]
                if let Some((ws, private)) = memory_snapshot() {
                    crate::logging::info(
                        "lansync.memguard",
                        &format!(
                            "运行内存：工作集 {} MB，私有 {} MB",
                            ws / (1024 * 1024),
                            private / (1024 * 1024)
                        ),
                    );
                }
                last_report = Instant::now();
            }
        }
        });
    if let Err(err) = spawn {
        STARTED.store(false, Ordering::SeqCst);
        crate::logging::warn("lansync.memguard", &format!("启动内存守护线程失败：{err}"));
    }
}

/// 当前进程内存：(工作集, 私有提交)。
#[cfg(windows)]
fn memory_snapshot() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } == 0 {
        return None;
    }
    Some((c.WorkingSetSize, c.PagefileUsage))
}

/// 尽量回收工作集，-1/-1 是 Windows 约定的「尽量回收」。
#[cfg(windows)]
fn trim_working_set() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    let before = memory_snapshot()?.0;
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
    let after = memory_snapshot().map(|x| x.0).unwrap_or(before);
    Some((before, after))
}

#[cfg(test)]
mod tests {
    use super::try_claim_start;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn start_claim_is_idempotent() {
        let flag = AtomicBool::new(false);
        assert!(try_claim_start(&flag), "第一次启动必须被放行");
        assert!(!try_claim_start(&flag), "第二次调用不得再起线程");
        assert!(!try_claim_start(&flag), "第三次调用同样幂等");
    }
}
