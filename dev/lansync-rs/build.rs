//! 构建脚本：跟踪图标资源变化（内嵌 PNG/ICO，无外部运行时依赖）。

fn main() {
    println!("cargo:rerun-if-changed=assets/lansync.ico");
    println!("cargo:rerun-if-changed=assets/lansync.png");
}