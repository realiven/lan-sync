//! 设置页「软件更新」内嵌面板控制器。
//!
//! 1.0.3 起更新不再是独立弹窗：检查更新、立即更新、状态与更新说明都画在设置窗口
//! 的「软件更新」卡片里，主窗口 → 设置窗口最多两级，不再叠加第三层窗口。

pub const UPDATE_CHECK_ID: usize = 2003;
pub const UPDATE_APPLY_ID: usize = 2007;
pub const UPDATE_CHECK_DONE_MSG: u32 = 0x8001;
pub const UPDATE_TIMER_ID: usize = 2;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use crate::native_theme as theme;
    use crate::orchestrator::Orchestrator;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        KillTimer, PostMessageW, SendMessageW, SetTimer,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn set_text(hwnd: HWND, text: &str) {
        if hwnd.is_null() {
            return;
        }
        let buf = wide(text);
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd, buf.as_ptr()) };
    }

    /// 更新说明文本：换内容后滚回顶部，避免沿用上次滚动位置。
    fn set_details_text(hwnd: HWND, text: &str) {
        if hwnd.is_null() {
            return;
        }
        set_text(hwnd, text);
        unsafe {
            SendMessageW(hwnd, 0x00B1, 0, 0); // EM_SETSEL 光标移到开头
            SendMessageW(hwnd, 0x00B7, 0, 0); // EM_SCROLLCARET
        }
    }

    /// 进度/失败日志：滚动到末尾，让用户始终看到最新一步。
    fn set_progress_text(hwnd: HWND, text: &str) {
        if hwnd.is_null() {
            return;
        }
        set_text(hwnd, text);
        unsafe {
            SendMessageW(hwnd, 0x00B1, usize::MAX, -1); // EM_SETSEL(-1,-1) 移到末尾
            SendMessageW(hwnd, 0x00B7, 0, 0); // EM_SCROLLCARET
        }
    }

    /// 绑定到设置窗口的内嵌更新面板：只操作宿主窗口里的控件与状态文本。
    pub struct Panel {
        host: Arc<Orchestrator>,
        dialog: HWND,
        details: HWND,
        result: Arc<Mutex<Option<Value>>>,
        alive: Arc<AtomicBool>,
        status: String,
        details_shown: String,
        timer_on: bool,
        checking: bool,
        available: bool,
        auto_supported: bool,
        /// 最近一次显示的检查结果快照：后台自动检查完成后据此自动刷新界面。
        last_info: Value,
        /// 是否正在跟踪一次进行中的更新任务（运行中/刚点立即更新）。
        job_watch: bool,
        /// 面板代号：检查线程投递完成消息时携带；设置窗口关闭后重开，
        /// 旧线程的迟到消息不会作用到新面板上。
        generation: u64,
    }

    impl Panel {
        pub unsafe fn new(host: Arc<Orchestrator>, dialog: HWND, details: HWND) -> Self {
            static NEXT_GEN: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            let info = host.update_info_snapshot();
            let job = host.update_job_snapshot();
            let auto_supported = host.auto_update_supported();
            let mut panel = Self {
                host,
                dialog,
                details,
                result: Arc::new(Mutex::new(None)),
                alive: Arc::new(AtomicBool::new(true)),
                status: String::new(),
                details_shown: String::new(),
                timer_on: false,
                checking: false,
                available: false,
                auto_supported,
                last_info: info.clone(),
                job_watch: false,
                generation: NEXT_GEN.fetch_add(1, Ordering::SeqCst),
            };
            panel.show_info(&info);
            if job.get("running").and_then(|v| v.as_bool()) == Some(true) {
                panel.job_watch = true;
                panel.on_timer();
            } else if let Some(error) = job
                .get("error")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
            {
                // 重开设置时保留上一次更新失败的结果，不假装什么都没发生。
                panel.set_status(format!("更新失败：{error}"));
                panel.update_progress_details(&job, error, false);
                panel.enable(UPDATE_CHECK_ID, true);
                panel.enable(UPDATE_APPLY_ID, panel.available && panel.auto_supported);
            }
            // 定时器常开：除了进度，还负责发现后台自动检查完成后的新结果。
            panel.start_timer();
            panel
        }

        pub fn status(&self) -> &str {
            &self.status
        }

        fn set_status(&mut self, text: String) {
            if self.status == text {
                return;
            }
            self.status = text;
            if !self.dialog.is_null() {
                unsafe { InvalidateRect(self.dialog, std::ptr::null(), 0) };
            }
        }

        fn set_details(&mut self, text: &str) {
            self.details_shown = text.to_string();
            set_details_text(self.details, text);
        }

        fn update_progress_details(&mut self, job: &Value, error: &str, running: bool) {
            let mut text = format!("当前版本：v{}\r\n", crate::VERSION);
            if let Some(lines) = job.get("details").and_then(|v| v.as_array()) {
                for line in lines {
                    if let Some(line) = line.as_str().filter(|v| !v.is_empty()) {
                        text.push_str(line);
                        text.push_str("\r\n");
                    }
                }
            }
            if !running && !error.is_empty() {
                text.push_str("\r\n失败原因：");
                text.push_str(error);
                text.push_str("\r\n");
            }
            if text != self.details_shown {
                self.details_shown = text.clone();
                set_progress_text(self.details, &text);
            }
        }

        fn enable(&self, id: usize, enabled: bool) {
            if !self.dialog.is_null() {
                unsafe { theme::enable_control(self.dialog, id as i32, enabled) };
            }
        }

        fn show_info(&mut self, info: &Value) {
            let available = info.get("available").and_then(|v| v.as_bool()) == Some(true);
            let latest = info.get("latest").and_then(|v| v.as_str()).unwrap_or("");
            let error = info.get("error").and_then(|v| v.as_str()).unwrap_or("");
            let known = info.get("available").is_some()
                || info.get("latest").is_some()
                || !error.is_empty();
            self.available = available;
            self.auto_supported = self.host.auto_update_supported();
            if !known {
                self.set_status("尚未检查更新，点「检查更新」获取最新版本信息。".into());
                self.set_details(&format!(
                    "当前版本：v{}\r\n\r\n点「检查更新」后会显示最新版本与更新说明。",
                    crate::VERSION
                ));
                self.enable(UPDATE_CHECK_ID, true);
                self.enable(UPDATE_APPLY_ID, false);
                return;
            }
            // 部分底层错误自带“检查更新失败：”前缀，拼状态文本时去掉重复前缀。
            let clean_error = error.strip_prefix("检查更新失败：").unwrap_or(error);
            if available {
                if self.auto_supported {
                    self.set_status(format!(
                        "发现新版本 v{latest}（当前 v{}），点「立即更新」。",
                        crate::VERSION
                    ));
                } else {
                    self.set_status(format!(
                        "发现新版本 v{latest}（当前 v{}）；开发/测试运行不能自动更新，请手动下载便携包。",
                        crate::VERSION
                    ));
                }
            } else if !error.is_empty() {
                self.set_status(format!("检查更新失败：{clean_error}"));
            } else if !latest.is_empty()
                && crate::updater::is_newer(crate::VERSION, latest)
            {
                // 开发/内测版本号高于线上最新版：不能显示“已是最新版本”，
                // 否则和下面的“最新版本：v…”自相矛盾。
                self.set_status(format!(
                    "本机 v{} 高于已发布的最新版 v{latest}（开发/内测版本）。",
                    crate::VERSION
                ));
            } else {
                self.set_status(format!("已是最新版本 v{}。", crate::VERSION));
            }
            let notes = info
                .get("notes")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .unwrap_or("（没有更新说明）");
            let details = if !available && !error.is_empty() {
                // 检查失败时不能再说“最新版本 = 当前版本”，那会误导用户以为已是最新。
                format!(
                    "当前版本：v{}\r\n检查失败：{clean_error}\r\n\r\n请检查网络或代理后重试。",
                    crate::VERSION
                )
            } else if !available
                && !latest.is_empty()
                && crate::updater::is_newer(crate::VERSION, latest)
            {
                format!(
                    "当前版本：v{}\r\n已发布最新版本：v{latest}\r\n\r\n本机版本高于线上发布版（开发/内测构建）。",
                    crate::VERSION
                )
            } else {
                format!(
                    "当前版本：v{}\r\n最新版本：v{}\r\n\r\n{}",
                    crate::VERSION,
                    if latest.is_empty() { crate::VERSION } else { latest },
                    notes
                )
            };
            self.set_details(&details);
            self.enable(UPDATE_CHECK_ID, true);
            self.enable(UPDATE_APPLY_ID, available && self.auto_supported);
        }

        pub fn check(&mut self) {
            if self.checking {
                return;
            }
            self.checking = true;
            self.set_status("正在检查更新…".into());
            self.set_details("正在检查更新，请稍候…");
            self.enable(UPDATE_CHECK_ID, false);
            self.enable(UPDATE_APPLY_ID, false);
            let host = Arc::clone(&self.host);
            let result = Arc::clone(&self.result);
            let alive = Arc::clone(&self.alive);
            let dialog = self.dialog as isize;
            let generation = self.generation;
            let spawned = std::thread::Builder::new()
                .name("lansync-update-check".into())
                .spawn(move || {
                    let info = host.check_update(true);
                    if let Ok(mut guard) = result.lock() {
                        *guard = Some(info);
                    }
                    if alive.load(Ordering::SeqCst) {
                        unsafe {
                            PostMessageW(
                                dialog as _,
                                UPDATE_CHECK_DONE_MSG,
                                generation as usize,
                                0,
                            )
                        };
                    }
                });
            if spawned.is_err() {
                self.checking = false;
                self.set_status("检查更新失败：无法启动检查线程。".into());
                self.enable(UPDATE_CHECK_ID, true);
                self.enable(UPDATE_APPLY_ID, false);
            }
        }

        pub fn apply(&mut self) {
            if !self.available {
                self.set_status("当前没有可用的更新，请先点「检查更新」。".into());
                return;
            }
            self.enable(UPDATE_CHECK_ID, false);
            self.enable(UPDATE_APPLY_ID, false);
            match self.host.apply_update() {
                Ok(_) => {
                    self.job_watch = true;
                    self.set_status("正在准备更新…".into());
                    // 上一次失败会停掉轮询定时器；再次开始更新时必须重新开启，
                    // 否则界面会永远停在「正在准备更新…」看不到进度和结果。
                    self.start_timer();
                }
                Err(err) => {
                    self.set_status(format!("无法更新：{err}"));
                    self.enable(UPDATE_CHECK_ID, true);
                    self.enable(UPDATE_APPLY_ID, self.available && self.auto_supported);
                }
            }
        }

        pub fn on_timer(&mut self) {
            // 后台自动检查完成后（ticker 每 60 秒判断到期），设置页开着也能自动
            // 换成最新结果，不必关闭重开。
            let info = self.host.update_info_snapshot();
            if info != self.last_info {
                self.last_info = info.clone();
                if !self.checking && !self.job_watch {
                    self.show_info(&info);
                }
            }
            if !self.job_watch {
                return;
            }
            // 只拷贝更新任务状态，避免每 500ms 构造整份快照（文件夹/设备/传输列表）。
            let job = self.host.update_job_snapshot();
            if job.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                return;
            }
            let running = job.get("running").and_then(|v| v.as_bool()) == Some(true);
            let phase = job.get("phase").and_then(|v| v.as_str()).unwrap_or("");
            let percent = job.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let ok = job.get("ok").and_then(|v| v.as_bool());
            let error = job.get("error").and_then(|v| v.as_str()).unwrap_or("");
            if running {
                self.enable(UPDATE_CHECK_ID, false);
                self.enable(UPDATE_APPLY_ID, false);
                self.set_status(format!("{phase} · {percent:.0}%"));
                self.update_progress_details(&job, "", true);
            } else if ok == Some(true) {
                self.job_watch = false;
                self.set_status("更新完成，程序正在重启。".into());
                self.update_progress_details(&job, "", false);
                self.stop_timer();
            } else if !error.is_empty() {
                self.job_watch = false;
                self.set_status(format!("更新失败：{error}"));
                // 失败时把完整错误写进多行详情框（状态行单行可能被截断），
                // 并保留「立即更新」可重试，不必重新检查一遍更新。
                self.update_progress_details(&job, error, false);
                self.enable(UPDATE_CHECK_ID, true);
                self.enable(UPDATE_APPLY_ID, self.available && self.auto_supported);
            } else {
                self.job_watch = false;
                self.set_status("更新状态未知，请重试或查看日志。".into());
                self.enable(UPDATE_CHECK_ID, true);
                self.enable(UPDATE_APPLY_ID, self.available && self.auto_supported);
            }
        }

        pub fn on_check_done(&mut self, generation: usize) {
            if generation != 0 && generation != self.generation as usize {
                // 上一个设置窗口留下的迟到消息（HWND 已被新窗口复用），直接忽略。
                return;
            }
            self.checking = false;
            let info = self
                .result
                .lock()
                .ok()
                .and_then(|mut guard| guard.take())
                .unwrap_or(Value::Null);
            if info.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                self.set_status("检查更新失败：没有返回结果。".into());
                self.enable(UPDATE_CHECK_ID, true);
                self.enable(UPDATE_APPLY_ID, false);
            } else {
                self.last_info = info.clone();
                self.show_info(&info);
            }
        }

        pub fn cleanup(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
            self.stop_timer();
            self.dialog = std::ptr::null_mut();
            self.details = std::ptr::null_mut();
        }

        fn start_timer(&mut self) {
            if !self.timer_on && !self.dialog.is_null() {
                unsafe { SetTimer(self.dialog, UPDATE_TIMER_ID, 500, None) };
                self.timer_on = true;
            }
        }

        fn stop_timer(&mut self) {
            if self.timer_on {
                unsafe { KillTimer(self.dialog, UPDATE_TIMER_ID) };
                self.timer_on = false;
            }
        }
    }
}

#[cfg(windows)]
pub use imp::Panel as UpdatePanel;
