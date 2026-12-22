//! 构建脚本：跟踪内嵌资源变化，并把 WebView2Loader.dll 复制到 exe 同目录。
//!
//! WebView2 窗口需要 loader DLL 与 exe 放在一起；用 build.rs 自动复制，
//! 保证 cargo build（debug/release）和构建脚本产物都带上它，不靠手动拷贝。

use std::path::PathBuf;

fn main() {
    // 内嵌图标与前端资源：任一变化都重新编译。
    for asset in [
        "assets/lansync.ico",
        "assets/lansync.png",
        "assets/index.html",
        "assets/style.css",
        "assets/app.js",
        "assets/WebView2Loader.dll",
    ] {
        println!("cargo:rerun-if-changed={asset}");
    }

    // OUT_DIR 形如 target/<profile>/build/lansync-<hash>/out，也可能是
    // target/<profile>/build/lansync/<hash>/out（cargo 的 build-dir 布局随版本变化）。
    // 不能按固定层数上溯：从 OUT_DIR 向上找到名为 `build` 的目录，其父目录即
    // target/<profile>/，与最终 exe 同目录。
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR 未设置"));
    let profile_dir = {
        let mut dir = out.as_path();
        let mut found = None;
        loop {
            if dir.file_name().and_then(|name| name.to_str()) == Some("build") {
                found = dir.parent().map(|p| p.to_path_buf());
                break;
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => break,
            }
        }
        found
    };
    let Some(profile_dir) = profile_dir else {
        return;
    };
    let src = PathBuf::from("assets/WebView2Loader.dll");
    let dst = profile_dir.join("WebView2Loader.dll");
    if !src.exists() {
        // 资源文件缺失时交给调用方发现，不在这里 panic 阻断纯后端构建。
        return;
    }
    if let (Ok(a), Ok(b)) = (std::fs::metadata(&src), std::fs::metadata(&dst)) {
        if a.len() == b.len() {
            return;
        }
    }
    let _ = std::fs::copy(&src, &dst);
}
