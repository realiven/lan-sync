//! LanSync 核心库。
//!
//! 模块划分与 Python 版一一对应，便于逐条对照行为：
//! - 基础：util / hashing / identity / config / ignore
//! - 存储：sqlite（系统 winsqlite3 的薄封装）/ store
//! - 文件：scanner / transfer / trash
//! - 网络与引擎自 M2 起加入。

pub mod appupdate;
pub mod assets;
pub mod cli;
pub mod config;
pub mod demo;
pub mod dialer;
pub mod discovery;
pub mod engine;
pub mod hashing;
pub mod identity;
pub mod ignore;
pub mod logging;
pub mod orchestrator;
pub mod progress;
pub mod protocol;
pub mod scanner;
pub mod selftest;
pub mod server;
pub mod service_windows;
pub mod shortcut;
pub mod sqlite;
pub mod store;
pub mod testbed;
pub mod transfer;
pub mod trash;
pub mod tray;
pub mod updater;
pub mod util;
pub mod web;
pub mod window;

#[cfg(test)]
pub mod testutil;

pub const APP_NAME: &str = "LanSync";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");