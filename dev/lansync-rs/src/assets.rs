//! 编译进 exe 的资源：图标 + WebView2 前端页面。
//! 前端全部内嵌，不读磁盘、不依赖外部文件，整个程序仍可单目录拷走。

pub const ICON_ICO: &[u8] = include_bytes!("../assets/lansync.ico");
pub const ICON_PNG: &[u8] = include_bytes!("../assets/lansync.png");

pub const INDEX_HTML: &str = include_str!("../assets/index.html");
pub const APP_JS: &str = include_str!("../assets/app.js");
pub const STYLE_CSS: &str = include_str!("../assets/style.css");
