# 更新日志

本项目遵循语义化版本：`主版本.次版本.修订号`。

## v1.0.0 · 现代 WebView2 界面 + 轻量模式（2026-12-21）

LanSync 全新起点（git 历史归零重建，旧版原生界面归档于 `D:\Backup\lan-sync-archive-20261221\`）。**界面从原生 Win32 自绘换成现代 WebView2 内嵌窗口**，并加入**轻量模式**解决 WebView2 内存占用；同步内核、协议 v5、signed-v2 签名握手、加密、全部 HTTP API 保持不变，功能一个不少。

- **界面**：`webui.rs` 内嵌 WebView2 窗口（几何记忆、居中、深浅色主题、关窗进托盘、失败回退浏览器）；前端 `assets/index.html|style.css|app.js` 内嵌进 exe，左侧导航 + 卡片式布局 + 深浅色主题 + 实时进度（SSE）；经 `web.rs` 的 31 个 API + SSE 与后端通信；全部功能（文件夹增删改/暂停启用/授权、配对码、手动对端、共享邀请接受拒绝、回收区恢复删除清空、冲突解决、设置、更新）可在界面操作。
- **轻量模式（默认开启）**：关窗时真正 drop WebView2（6 个子进程退出、释放约 390MB），只留宿主窗口 + 托盘 + 进程内同步后端；点托盘经 `EventLoopProxy` 发事件重建 WebView。设置页可关闭该开关退回「关窗仅隐藏」。实测：开窗 433MB → 关窗 48MB（WebView2 进程 6→0）→ 唤回 442MB。
- **资源占用**：`memguard.rs` 内存守护（每 5 分钟检查、连续空闲 15 分钟且工作集 >200MB 才换出页、每 6 小时记运行内存日志）；WebView2 启动参数封顶缓存 200MB、关闭后台联网/组件更新/翻译/投屏扫描。
- **打包**：`build.rs` 自动复制 `WebView2Loader.dll` 到 exe 同目录；`build.ps1` 便携包带 DLL + 两行 `SHA256SUMS.txt`；Release 含裸 exe + DLL + 便携 zip + 校验。
- **自动更新**：支持一并下载/替换/回滚 `WebView2Loader.dll`（与 exe 同步替换，失败自动回滚旧版）。
- **代码审查修复**：逐行审查前端与后端，确认 63 个问题并修复 60 项（含：轻量模式无法退出致自动更新回滚的高严重度 bug、主题不读后端重启不生效、检查更新结果被 SSE 刷新冲掉、手动对端端口重复、/api/hello 泄露 data_dir、跨站 Origin 校验、令牌比较时间侧信道、SSE 并发配额、更新脚本校验放宽、ACL 失败不回滚等）；2 项误报、1 项性能观察项如实记录。报告见 `.runtime/runs/20261220-code-review/`。
- **验证**：单测 **200 通过 / 3 ignored**、clippy release 0 error、release 0 warning、交互测试 **87 项全过**、selftest 61/61、demo 双向 24MB 100%、轻量模式实测、exe 冒烟全过（401/200、favicon、hello、SSE、单实例、退出干净、哈希不变、日志脱敏）。
