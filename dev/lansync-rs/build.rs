//! 构建脚本：把 WebView2Loader.dll 放到 exe 同目录。
//!
//! wry 在 Windows 上通过 WebView2Loader.dll 加载系统 WebView2 运行时。
//! 这个 DLL 必须和 exe 放在一起，否则双击会报“找不到模块”。编译期从
//! assets/ 复制到产物目录，本地构建不用手工拷。

use std::path::{Path, PathBuf};

fn main() {
    copy_webview_loader();

    // 图标资源（PE 里的 RT_GROUP_ICON）在 M4 接上；当前先保证窗口/托盘
    // 运行时图标来自内嵌 PNG。
    println!("cargo:rerun-if-changed=assets/lansync.ico");
    println!("cargo:rerun-if-changed=assets/lansync.png");
}

/// OUT_DIR 形如 `target/<profile>/build/<pkg>/<hash>/out`，
/// 往上数四层就是 `<profile>` 目录，也就是最终 exe 的位置。
fn copy_webview_loader() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest.join("assets").join("WebView2Loader.dll");
    if !src.exists() {
        return;
    }
    println!("cargo:rerun-if-changed=assets/WebView2Loader.dll");

    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let Some(profile_dir) = PathBuf::from(out_dir).ancestors().nth(4).map(PathBuf::from) else {
        return;
    };
    if !profile_dir.is_dir() {
        return;
    }
    let dst = profile_dir.join("WebView2Loader.dll");
    let same = match (std::fs::metadata(&dst), std::fs::metadata(&src)) {
        (Ok(d), Ok(s)) => d.len() == s.len(),
        _ => false,
    };
    if !same {
        let _ = std::fs::copy(&src, &dst);
    }
}

#[allow(dead_code)]
fn exists(p: &Path) -> bool {
    p.exists()
}