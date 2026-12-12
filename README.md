# LanSync · 局域网文件夹自动同步

Rust 实现的局域网双向文件夹同步工具：**内嵌 WebView2 单窗口**（没有地址栏/标签页，像 Edge 把网页安装成应用），不需要打开系统浏览器。同步引擎、SQLite 台账、UDP 发现、托盘、Windows 服务、自动更新全部由 Rust 实现。

- 仓库：`realiven/lan-sync`
- 版本：`1.0.0`
- 平台：Windows 10/11 x64

## 5 分钟上手

1. 解压 `lan-sync-portable-1.0.0.zip`，双击 `lan-sync.exe`。程序打开自己的窗口，不弹浏览器。
2. 任意一台 → 右上角「设置」→「复制配对码」；其他每台 →「设置」→ 粘贴 →「完成配对」。
3. 各台电脑点左侧「＋ 添加」选择文件夹；**同名文件夹**会自动配对同步。
4. 连上的电脑会出现在「局域网设备」里，文件开始自动同步。

关窗只是隐藏到托盘，同步继续；托盘右键「退出 LanSync」才真正结束。

```
┌────────────── 本机 ──────────────┐          ┌──────────── 另一台电脑 ───────────┐
│  内嵌 WebView2 单窗口             │          │  同样的程序（exe）                 │
│  Web 控制台 127.0.0.1:8787 + SSE  │          │  同样的 Web 控制台                 │
│  同步引擎 · SQLite 台账 · 扫描器  │◀── TCP ──▶│  同步引擎 · SQLite 台账 · 扫描器   │
│  UDP 组播发现 8789                │          │  UDP 组播发现 8789                 │
└───────────────────────────────────┘          └────────────────────────────────────┘
```

## 安装

Release 中的 `lan-sync-portable-1.0.0.zip` 解压即用，包含：

```
lan-sync.exe          规范名
LanSync.exe           兼容旧名的同字节副本
WebView2Loader.dll    内嵌窗口必需，必须与 exe 同目录
SHA256SUMS.txt
```

系统需要 WebView2 运行时（Windows 10 1803+ / Windows 11 通常自带 Edge WebView2）。缺失时会自动回退到独立配置的 Edge/Chrome 窗口。

### 系统级安装

```text
lan-sync.exe install            注册 Windows 服务 LanSync（管理员，开机自启）
lan-sync.exe install --user     写入 HKCU Run 登录自启（无需管理员）
lan-sync.exe uninstall          删除服务/自启/桌面快捷方式（数据目录保留）
lan-sync.exe start|stop|status  服务启停与状态
lan-sync.exe shortcut           创建桌面快捷方式（--remove 删除）
```

服务名固定为 `LanSync`，数据目录：

- 普通运行：`%LOCALAPPDATA%\LanSync`
- 服务运行：`C:\ProgramData\LanSync`

## 功能

- **三方裁决**：本地清单 / 对端清单 / 每对端基线；同一文件只有一侧相对基线变化时做干净单向更新。
- **冲突隔离**：双方都改且内容不同时按 mtime 决胜（±2 秒内用内容字典序确定性决胜）；败者改名为 `名称 (冲突副本 设备 时间).扩展名`，绝不静默覆盖；同一原文件最多保留 10 份。
- **删除安全**：连续两次扫描都缺失才写墓碑；删除前复核台账与磁盘 hash；先移入 `trash/<folder>/<时间戳>/` 再删；只剪空目录；传播删除 30 天内可恢复。
- **忽略规则**：Syncthing 风格 first-match-wins，支持 `!` 例外、前导 `/` 锚定、`**`、目录规则与共享根 `.lansyncignore`。
- **实时控制台**：逐条传输进度、速度、ETA、冲突、活动日志、文件夹/设备状态；SSE 推送，断线自动重连。
- **单窗口体验**：WebView2 内嵌窗口、窗口位置记忆、下载接管、发布版关闭 DevTools；WebView2 不可用时回退浏览器。
- **托盘**：打开界面 / 立即同步 / 退出；关窗隐藏不中断同步。
- **单实例**：同一数据目录只允许一个进程；再次双击 exe 会把已有窗口叫回前台。
- **自动更新**：GitHub Release 检查（API → 重定向 → 本机代理端口），按当前 exe 名选择资产，SHA256 校验，exe + `WebView2Loader.dll` 一起替换，双名入口保持同版本。

## 命令行

```text
lan-sync.exe                           前台运行（默认：Web 控制台 + 内嵌窗口 + 托盘）
lan-sync.exe run --data-dir <目录>     指定数据目录
  --no-ui                              不启动 Web 控制台/窗口
  --no-browser / --no-window           不打开任何 UI 客户端
  --no-tray                            不创建托盘
  --no-discovery                       关闭 UDP 发现，只用手动对端
  --background                         后台运行（登录自启用）
  --wait-lock                          更新重启时等待旧的单实例锁
lan-sync.exe selftest --workdir <目录> 双节点端到端自检（真实 TCP/SQLite）
lan-sync.exe demo --workdir <目录> --duration 45
lan-sync.exe --version
```

测试/自动化启动务必带 `--data-dir`、`--no-tray --no-browser --no-discovery`，并使用 18787/18788/18789 等测试端口，避免抢用在用的 8787/8788/8789。

## 开发与验证

源码在 `dev/lansync-rs/`（Rust 2021，Windows GNU 工具链）：

```bash
cd dev/lansync-rs
cargo test                 # 80 项单元测试
cargo build                # debug
./target/debug/lan-sync.exe selftest --workdir ../../.runtime/tmp/selftest
./target/debug/lan-sync.exe demo --workdir ../../.runtime/tmp/demo --duration 45
```

构建 Release：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File dev/lansync-rs/scripts/build.ps1
```

产物写入项目根 `dist/`：`lan-sync.exe`、`LanSync.exe`（同字节）、`WebView2Loader.dll`、`SHA256SUMS.txt`、`lan-sync-portable-<版本>.zip`。

本机没有 MSVC 与 NSIS：构建使用 Rust 自带的 `x86_64-pc-windows-gnu` 工具链，SQLite 通过系统 `winsqlite3.dll` 动态加载，因此**不需要 C 编译器**。

## 目录

```
dev/lansync-rs/           Rust 源码、单元测试、构建脚本、内嵌前端资源
.runtime/                 测试运行时根（runs/cache/tmp，已忽略）
dist/                     构建产物（已忽略）
```

## 数据与兼容

- 配置 `config.json` 与台账 `state.db` 位于数据目录；SQLite 使用 WAL；未知配置字段原样保留。
- 明文 TCP，仅适用于可信局域网；不做 TLS。
- 夹带忽略/超限/符号链接/读不到的文件不会被当成删除；不处理符号链接、硬链接、稀疏文件。

## 已知限制

- 目录删除/重命名后，对端可能残留空目录。
- 冲突裁决基于 mtime，不维护版本向量；极端时钟异常退化为内容字典序。
- 无 CI，所有验证必须本地完成。

## 许可

个人项目，自用为主。