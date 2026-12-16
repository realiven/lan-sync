//! 编译进 exe 的图标资源（纯原生界面，不再内嵌 HTML/JS/CSS）。

pub const ICON_ICO: &[u8] = include_bytes!("../assets/lansync.ico");
pub const ICON_PNG: &[u8] = include_bytes!("../assets/lansync.png");
