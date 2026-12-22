//! LanSync 核心库。
//!
//! 模块划分与职责：
//! - 基础：util / hashing / identity / config / ignore
//! - 存储：sqlite（系统 winsqlite3 的薄封装）/ store
//! - 文件：scanner / transfer / trash
//! - 网络与引擎自 M2 起加入。

pub mod appupdate;
pub mod assets;
pub mod cli;
pub mod config;
pub mod conn;
pub mod device_key;
pub mod demo;
pub mod crypto;
pub mod dialer;
pub mod discovery;
pub mod engine;
pub mod hashing;
pub mod identity;
pub mod ignore;
pub mod logging;
pub mod memguard;
// 原生 Win32 自绘界面（native_ui/dialogs/add/folders/share/conflicts/update）
// 已于 2026-12-20 整体换成 WebView2 前端，遗留源文件于 2026-12-23 清理
// （历史见 git 与归档 D:\Backup\lan-sync-archive-20261221）。
// 只留 native_theme（DPI 感知等）与 window（HWND 桥，供托盘唤回）。
pub mod native_theme;
pub mod orchestrator;
pub mod pairing;
pub mod pool;
pub mod progress;
pub mod protocol;
pub mod resume;
pub mod scanner;
pub mod selftest;
pub mod server;
pub mod service_windows;
pub mod shortcut;
pub mod sqlite;
pub mod store;
pub mod task_progress;
pub mod testbed;
pub mod transfer;
pub mod trash;
pub mod tray;
pub mod updater;
pub mod util;
pub mod watcher;
pub mod web;
pub mod webui;
pub mod window;

#[cfg(test)]
pub mod testutil;

pub const APP_NAME: &str = "LanSync";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");