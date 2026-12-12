//! 编译进 exe 的前端资源与图标。

pub const INDEX_HTML: &str = include_str!("../assets/index.html");
pub const APP_JS: &str = include_str!("../assets/app.js");
pub const STYLE_CSS: &str = include_str!("../assets/style.css");
pub const LOGO_SVG: &str = include_str!("../assets/logo.svg");
pub const ICON_ICO: &[u8] = include_bytes!("../assets/lansync.ico");
pub const ICON_PNG: &[u8] = include_bytes!("../assets/lansync.png");