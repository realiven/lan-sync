# LanSync · 项目说明

## 项目记忆（DSH · 迁移自 Claude Code）

> 2026-12-18 把 Claude Code 的 LanSync 项目记忆迁入本项目：**完整细节在 `.dsh/memory/`（25 份，逐字原样复制）**，索引 `.dsh/memory/MEMORY.md`，需要细节时用 read 工具查看对应文件（正文里的 `[[名称]]` 即同目录 `<名称>.md`）。`.dsh/` 被 `.gitignore` 的 `.*/` 忽略，不入库；原始 Claude 记忆保持不动。原记忆写作时间早于本会话，个别版本表述（1.0.4/1.0.5）与当前仓库 1.0.3 不一致，以当前代码和本文件为准。
> **接手进行中任务先读交接文档**：最新一轮的 `.runtime/runs/<最新>/HANDOFF.md`（若存在）；2026-12-18 的 UI/主题/100 问题审计已收尾并发布 v1.0.3，报告在 `.runtime/runs/20261218-0833-ui-theme-audit/report.md`。

### 项目记忆索引

- `lansync-project-state.md` — 当前状态（2026-12-18 09:07）：已发布 v1.0.2（提交 16f16a2）；工作区进行中（34 个源码文件未提交、HANDOFF 列明已修/待修）；在用版只读诊断（PID 22308 僵尸、1.0.0/1.0.1 首次升级需手动覆盖一次）；哈希/基线/待办
- `lansync-open-issues.md` — 1.0.2 已修项清单、仍开放限制与受红线/环境限制的未覆盖测试
- `lansync-protocol-architecture.md` — 模块地图、协议 v2–v5、signed-v2 签名握手、身份绑定、同步/删除/恢复语义、安全加固与关键模块
- `lansync-ui-native.md` — 原生 Win32 界面：窗口/弹窗尺寸布局、主题、控件 helper、键盘/拖拽/测试钩子、更新器参数
- `lansync-ui-standards.md` — UI 规范：所有窗口居中、字号层级 20/14/13/12/24、输入框垂直居中/占位提示/焦点环、owner-draw 列表、弹窗键盘与校验
- `lansync-build-test-release.md` — 构建/发版流程、工具链与端口、测试命令与基线、P0–P2、审计门禁与历史报告
- `lansync-history.md` — 1.0.0 重构、git/仓库归零与 Release、三节点与共享授权里程碑、设计取舍
- `user-profile.md` — 用户画像：自述门外汉，要求彻底修复、大白话交付、发版后当前对话改名 `lan-sync v<版本>`
- `user-wants-complete-verified-fixes.md` — 要求彻底排查根因、修完测完再交付；未覆盖项能安全补测就补测
- `expect-test-evidence-after-changes.md` — 改动后重跑最小回归并主动列出测试数字、SHA256、门禁；不能用旧结果充数
- `scenario-testing-must-cover-real-ops.md` — 测试覆盖真实操作链（含恢复/反悔/再次删除、发起方与响应方），UI 用真实 OS 消息端到端
- `avoid-desktop-popups-during-tests.md` — 测试别弹用户桌面：隐藏桌面 `CreateDesktopW`+`PrintWindow`+`PostMessage`、剪贴板/快捷键/拖拽钩子、可见预览副本做法
- `minimize-resource-usage.md` — 最小资源占用原则：事件驱动/按需唤醒/流式/有界缓存，优化前后给实测数字
- `progress-ui-realtime.md` — 长任务 150–200ms 刷新，显示步骤/通道/速度/失败原因，不能停在固定百分比
- `follow-proven-reference-implementation.md` — 照抄可靠参考实现（ITM）的参数/重试/镜像/流程，禁止自创阈值
- `auto-continue-after-interrupt.md` — 中断后自行从最后步骤继续，不停在「要不要继续」的询问上；红线确认除外
- `read-only-investigation.md` — 非本项目/系统问题排查默认只读，先取证再报告，不改文件/证书/注册表
- `runtime-files-only-in-program-dir.md` — 运行数据只放 `<exe 所在目录>\data\`，不写 AppData/下载/临时目录；桌面快捷方式每个数据目录首次自检一次
- `prefer-in-app-auto-update.md` — 升级说明先写界面「检测更新」，便携包覆盖只作兜底
- `lansync-icon-design-preference.md` — 图标偏好：蓝底 `#2f6fe4` 圆角方块 + 居中白色文件夹，留白足、小尺寸可辨、多尺寸 ICO+SVG
- `github-access-needs-proxy.md` — github.com 网页/OAuth/gh 需走 `127.0.0.1:7877`；api.github.com 可直连；git push/gh 统一带代理
- `itm-updater-reference.md` — ITM 更新器参考：系统 curl 固定参数、每源重试 2 次、3 个镜像、只信官方 SHA256
- `itm-architecture-assessment.md` — ITM 架构判断：保留 WebView2 + 优化内核，不推荐 Win32 重写；提醒其 sync2 存在同类墓碑风险
- `windows-efs-key-tray-icon.md` — 通知区「文件夹+绿钥匙」是 Windows EFS（ITM EFS 单测触发），不是 LanSync
- `testing-and-dir-conventions.md` — 目录与测试约定：`dev/lansync-rs/` 唯一源码区、`.runtime/` 放测试产物、测试端口与隔离参数、在用版只读

## 项目身份

- slug: `lan-sync`
- display_name: `LanSync`（仅用于界面标题、托盘、日志、文档正文）
- exe: `lan-sync.exe`
- dev_exe: `lan-sync-dev.exe`（需要独立开发版入口时使用；日常直接运行 `target/debug/lan-sync.exe`）
- repo: `realiven/lan-sync`
- package_name: `lansync`（Rust crate 名；受标识符规则限制不能用连字符）
- conversation: `lan-sync vX.Y.Z`

### 兼容名与固定名

- **发布包含 `lan-sync.exe` + `WebView2Loader.dll`**：2026-12-20 起界面改为 WebView2 内嵌窗口，loader DLL 必须与 exe 同目录；不再提供 `LanSync.exe` 兼容副本，所有电脑按全新安装处理。WebView2 运行时缺失时自动回退系统浏览器（浏览器回退页 `/fallback`，完整前端在 `/`）。
- **Windows 服务名 / 登录自启注册名 `LanSync`**：用于服务管理器与自启项识别。
- **数据目录**：全部运行时文件只在程序目录 `data\` 下（`<exe 所在目录>\data`）：
  - `config.json`（设备名/配对码/共享文件夹/忽略规则/`theme`）、`state.db`（含 `-wal`/`-shm`）
  - `logs\`、`tmp\`（含 `resume\`）、`trash\`、`update\`、`exports\`
  - `lansync.lock`、`.native-window.json`、`.shortcut-created`、托盘/快捷方式图标缓存
  - 1.0.0 起**不再读取、不再迁移** `%LOCALAPPDATA%\LanSync` 或 `C:\ProgramData\LanSync`；旧版运行数据由用户清理，新版本不依赖系统目录。

## 目录约定

- `dev/lansync-rs/`：Rust 源码、单元测试、构建脚本、内嵌前端资源（唯一源码区）
- `.runtime/`：测试运行时根（`runs/ cache/ tmp/`），已 `.gitignore`；所有测试数据、报告、截图只放这里
- 在用版：用户当前便携版 `D:\apps-portable\lan-sync-portable\lan-sync.exe`（数据在 `data\`）；除非用户明确要求，**测试不启动、不改动、不写数据**，升级由用户自行完成
- `dist/`：构建产物（已 `.gitignore`，不入库）
- **项目根不设 `test/`，也不设 `TEST-PROMPT.md`**：Rust 单测源码在 `dev/lansync-rs/src/**/tests`，入库维护；测试规则即本文件

项目分类与目录/测试硬规则见全局记忆（原 `workspace-standards/STANDARD.md` 已废弃并入记忆）；本文件只写项目事实与专属规则。

## 测试要点（本文件即测试规则，无需另发提示词）

> 通用规则（角色、红线、隔离语义、记录格式）见全局记忆（原 `workspace-standards/STANDARD.md` 已并入）；本节只补项目专属内容。

| 项 | 值 |
|---|---|
| 测试对象 | 开发版：`target/release/lan-sync.exe` + `WebView2Loader.dll` 拷贝到 `.runtime/cache/` 后启动 ｜ 发布件：Release 便携包 ｜ 在用版：用户便携版（只读，不启动） |
| 启动方式 | 复制 `target/release/lan-sync.exe` 与 `WebView2Loader.dll` → `.runtime/cache/<副本>/lan-sync-test.exe`（DLL 必须同目录，否则界面回退浏览器），带 `--data-dir <测试目录> --no-tray --no-discovery`（只测同步/接口时再加 `--no-browser`；它会关闭 WebView2 窗口），测试端口 `18787/18788/18789`（备用 `18797/18798/18799`），绝不直接启动 `dist/` 原件 |
| 界面截图 | WebView2 界面用隐藏桌面 + `PrintWindow(hwnd,hdc,2)` 离屏截图（对 WebView2 有效，PrintWindow flag=2 即 PW_RENDERFULLCONTENT）：`.runtime/runs/20261220-webview2-ui/scripts/shot-webview.py`（参数 `dark`/`light` 强制主题）；debug 钩子 `LANSYNC_TEST_THEME=dark|light`。无头 Edge 在本环境卡住，不用 |
| 轻量模式 | 默认开启：关窗 drop WebView2（6 子进程退出、释放约 390MB），点托盘经 `EventLoopProxy` 重建；设置页 `lightweight_mode=false` 可关掉退回「关窗仅隐藏」。实测开窗 435MB→关窗 48MB→唤回 456MB（`.runtime/runs/20261220-webview2-ui/evidence/`）。离屏验证脚本 `verify-lightweight.py`（debug 钩子 `LANSYNC_TEST_KEEP_TRAY=1` 模拟托盘驻留，因隐藏桌面无 explorer 托盘会创建失败） |
| 最小回归 | `cd dev/lansync-rs && cargo test`；`./target/debug/lan-sync.exe selftest --workdir <项目根>/.runtime/tmp/selftest` |
| 重点用例 | P0-01…P0-27（每次必覆盖，见下表）；发版前加 P1；界面专项加 P2 |
| 项目基线 | 版本 `1.0.12`（2026-12-23，全项目通查修复：一键配对后自动连接/回传失败不单边生效/忽略清等待/移除设备解绑/旧影子不压新设备/手动移除生效/共享邀请自动默认目录/文件夹未授权空闲/响应方 busy 不误记已同步/历史分页 total；更新页版本号与失败提示/hidden 按钮/失败卡片、设置页输入不被 SSE 清空、历史页总数与加载更多/输入法、回收区不闪、冲突页字段、主题持久化、授权显示、配对提醒、api 失败判定；已发布 Release v1.0.12，裸 exe 3,948,544 字节 SHA256 `b3580a77e8f077f3f4e1db316464acef23320c07997d24cd872bfe60e1c342cb`，DLL 162,264 字节 SHA256 `28b898e4433291c969cd4f3bc46377b195527ad9138df2fa57243ceb6717a6b9`，便携 zip 1,918,820 字节 SHA256 `31b6a2d159e97a9581404f32b0e15135ade9499e83c9c0d5cb8b8bd81602c21a`）：本轮实测 单测 219 + 2 通过 / 3 ignored、selftest 61/61、clippy release 0 error（仅既有风格 warning）、双节点离屏实测 16 条断言全 PASS、真实数据快照 8 页走查无 JS 错误；本轮报告 `.runtime/runs/20261223-full-audit2/`、`.runtime/runs/20261223-v1012-release/`；上一版报告 `.runtime/runs/20261223-status-address-fix/`、`.runtime/runs/20261223-real-load/`、`.runtime/runs/20261223-lightweight-latency/`；历史报告：`.runtime/runs/20261222-ui-clarity/`、`.runtime/runs/20261222-full-audit/`、`.runtime/runs/20261222-auto-pair/`、`.runtime/runs/20261220-code-review/`、`.runtime/runs/20261220-webview2-ui/`、`.runtime/runs/20261220-test-find-fix/`；旧版原生界面归档 `D:\Backup\lan-sync-archive-20261221\` |

### 项目事实

| 项 | 值 |
|---|---|
| 源码 | `dev/lansync-rs/src/`（Rust 2021，crate `lansync`）；界面为 WebView2：`webui.rs`（窗口壳 + 轻量模式：关窗 drop WebView2、托盘经 EventLoopProxy 重建）、`assets/index.html|style.css|app.js`（前端，内嵌进 exe）、`web.rs` 静态路由 + 31 个 API、`memguard.rs`（内存守护）；后端同步内核/协议/更新器原样保留 |
| 单测 | `cargo test`（模块内 `#[cfg(test)]`，当前 219 项通过 + 3 ignored：lib 219 通过 / 3 ignored + bin 2） |
| 构建 | `dev/lansync-rs/scripts/build.ps1` → `dist/lan-sync.exe`、`dist/WebView2Loader.dll`、`dist/SHA256SUMS.txt`（两行）、`dist/lan-sync-portable-<版本>.zip`（含 exe+DLL+校验）；`build.rs` 自动把 `assets/WebView2Loader.dll` 复制到 exe 同目录；**binutils 依赖 mingw 运行库**：`as.exe`/`dlltool.exe` 需要 `libintl-8.dll`、`libzstd.dll`、`libiconv-2.dll`，缺了在链接阶段报 `0xC0000135`，可从 `C:\Program Files\Git\ucrt64\bin` 复制进 `~/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/` |
| 工具链 | 仅 `x86_64-pc-windows-gnu`；无 MSVC、无 NSIS；SQLite 动态加载 `winsqlite3.dll`，不需要 C 编译器；WebView2 用 `wry 0.37 + tao 0.26`（本机缓存已验证可离线编译，导入库预生成无需 dlltool 动态生成） |
| 端口 | 产品 `127.0.0.1:8787`、同步 `8788`、发现 `8789`；测试用 `18787/18788/18789` |
| 数据目录 | 产品：`<exe 所在目录>\data`（全部运行时文件在程序目录内，不写系统目录/下载目录/临时目录）；1.0.0 起不读取/迁移 `%LOCALAPPDATA%\LanSync` / `C:\ProgramData\LanSync`；测试只写 `.runtime/cache/` 或 `--data-dir` 指定的 `.runtime/` 目录 |
| 版本来源 | `dev/lansync-rs/Cargo.toml` 单一来源；`/api/state` 用 `env!("CARGO_PKG_VERSION")`；`CHANGELOG.md` 同步记录 |
| 同步协议 | 当前最高 v5（文件 + 目录清单 + 文件夹会话互斥 + 共享邀请 + 分桶摘要 + 大文件块级续传/差分）。握手要求 `auth: signed-v2`：完整 hello/challenge transcript（含 `protocol_max`、文件夹、摘要、分桶摘要、`device_pub`、端口、nonce）经 HMAC-SHA256 绑定，并由每设备 ECDSA P-256 私钥签名（Windows CNG），会话密钥派生也混入 transcript；旧版未签名握手直接拒绝（不再是静默降级）。`config.json` 保存本机 `device_key` 与已授权设备的 `peer_keys`（device_id→公钥）；授权/待授权设备首次合法握手自动绑定公钥，之后同 device_id 但公钥不符一律拒绝；未授权陌生设备不写入绑定表。`folder_busy` 只发给 v3+，`share_*` 只发给 v4，`bucket_digests`/`buckets`/`blocks`/`push_need`/`pull_plan`/`pull_need` 只发给 v5。1.0.0 起清单条目追加可选第 5 项 `seen`、`delete` 追加可选 `deleted_at`；v5 对已有墓碑又出现在磁盘的文件一律按 `seen=false` 通告。冲突副本清理只删除本程序登记在台账中的副本，不误删用户同名的「冲突副本」文件。UDP 发现报文用 `cluster_secret` 经 HKDF 派生的密钥做 ChaCha20-Poly1305 加密+认证（线格式 `LS2 + 12B nonce + 密文`），不明文广播 `device_id`/文件夹清单，错误口令或篡改/旧明文报文直接忽略。断点文件 `<data_dir>\tmp\resume`，7 天清理 |
| 仓库 | `realiven/lan-sync`；**无 CI，全部验证必须本地完成**；`cargo clippy --release` 0 error（仅剩风格类 warning） |

### 专属红线

1. `dev/lansync-rs` 是唯一源码区；运行时产物一律 `.runtime/`。
2. **系统级命令绝对禁止**：`install/install --user/uninstall`、`start`、`stop`、`service`、`shortcut --remove`、`sc create/delete`、写注册表 `Run`。均按固定名 `LanSync` 注册，会抢在用服务/自启。agent 只验证代码与拒绝分支，真实注册由用户手动执行。
3. 不连真实局域网：不填真实 IP、不用真实配对码、不连真实电脑；多节点只用 `127.0.0.1` + `lansync.testbed`/`selftest`/`demo`。
4. 启动必须带隔离参数：`--data-dir`（或 `LANSYNC_HOME`）+ `--no-tray --no-browser --no-discovery`，且从 `.runtime/` 副本启动。
5. 不杀未知进程：禁止 `taskkill /IM LanSync.exe`、`Stop-Process -Name lan-sync`；只按记录 PID（含子进程树）结束，结束前核对进程名是 `lan-sync-test`。
6. 报告与截图不得出现 `cluster_secret`、`ui_token` 明文。
7. 不自动更新自己：开发/测试 exe 名称或路径会拒绝自更新（`updater::can_self_update`）。

### 专属命令

```bash
cd /d/Backup/Documents/agent-workspace/lan-sync-dev
git check-ignore -v .runtime/          # 应命中 .gitignore
mkdir -p .runtime/{runs,cache,tmp}
netstat -ano | grep -E ":(18787|18788|18789)\b" || echo "ports free"
export PATH="$HOME/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained:$PATH"
cd dev/lansync-rs && cargo test && cargo build
```

> 清理过 `target/` 后首次 `cargo test`/`cargo build` 需要上面的 self-contained PATH（提供 `dlltool.exe`/`as.exe` 及 mingw 运行库），否则报 `dlltool.exe: program not found`；`scripts/build.ps1` 与 `scripts/run-tests.ps1` 已自动加入。

端口配置（ASCII，无 BOM）：`{"sync_port":18788,"ui_port":18787,"multicast_port":18789,"discovery_enabled":false}`。

端口被占用：测试副本则换备用端口（不杀）；`lan-sync`/`LanSync` 则停手换端口并记录；其他程序也换。URL/配置/命令同步改；不占用 `8787/8788/8789`。

进程管理：

```powershell
$p = Start-Process -FilePath "$run\lan-sync-test.exe" -WorkingDirectory $run -PassThru -ArgumentList `
  'run','--data-dir',$data,'--no-tray','--no-browser','--no-discovery'
$p.Id | Set-Content "$run\pid.txt"
# 结束前核对 ProcessName -eq 'lan-sync-test'，再 taskkill /PID $testPid /T /F；勿用 $pid 作变量名
```

exe 冒烟：拷贝 `dist/lan-sync.exe` → `.runtime/cache/exe-smoke/`，记录 SHA256；验证版本、无令牌 401、正确令牌 200、favicon 200、单实例、退出干净、副本哈希不变、日志无令牌/口令。

数据快照（仅专项要求时，只读）：从在用版 `<exe 所在目录>\data` 只复制 `config.json`、`state.db` 到 `.runtime/cache/data-snapshot/`；`state.db` 被占用则改用空数据。不复制日志/更新/锁文件与共享内容；不写回；用完删除；报告注明来源/时间/清单。

### P0（每次必覆盖）

| ID | 场景 | 要点 / 预期 |
|---|---|---|
| P0-01 | 产物完整性 | `lan-sync.exe` + `SHA256SUMS.txt` 齐全且匹配；便携 zip 可解压 |
| P0-02 | 版本一致 | `Cargo.toml` / `CHANGELOG.md` / `/api/state` 三处一致 |
| P0-03 | 单元测试 | `cd dev/lansync-rs && cargo test`：0 失败 0 错误（当前 216 通过 + 3 ignored：lib 216 通过 / 3 ignored + bin 2） |
| P0-04 | 端到端自检 | `selftest` 全 PASS、退出码 0（当前 61 项，含三节点两文件夹并发、共享邀请/拒绝/撤销、空闲日志降噪、回收区恢复后再同步、手动放回（含发起方 A 场景）、同名修改大小不变、3MiB 块协商续传、回收区单条删除/清空） |
| P0-05 | exe 冒烟 | 版本、401/200、静态/favicon 200、单实例、干净退出、副本哈希不变 |
| P0-06 | 双节点演示 | `demo --duration 45`：A/B 双向同步；24MB 文件进度到 100% |
| P0-07 | Web 鉴权 | 无令牌/错令牌/正确令牌 → 401/401/200；SSE 先发 `hello` |
| P0-08 | 双向增改删 | 两侧目录树收敛；删除不复活 |
| P0-09 | 冲突隔离 | 双方各留两份、内容不丢、`名称 (冲突副本 …)` 可辨认；同文件最多 10 份 |
| P0-10 | 删除 vs 编辑 | 保留编辑内容并恢复文件（数据安全）；传播删除进回收区可恢复 |
| P0-11 | 配对成功 | 同 secret → 在线、双向同步 |
| P0-12 | 配对码不一致 | 握手拒绝、`online=False`、无数据传输（协议单测覆盖双向拒绝） |
| P0-13 | 特殊文件名 | 中文/空格/emoji/空文件/长文件名 → 同步后路径内容不变 |
| P0-14 | 忽略规则 | `.git/`、`*.tmp` 不同步，正常文件不受影响 |
| P0-15 | 暂停/启用 | 暂停不传；恢复后追平 |
| P0-16 | 断线重连 | 停 B → 改 A → 重启 B：自动补齐 |
| P0-17 | 共享邀请跨路径 | A 勾选 B 后 B 收到邀请；B 选择与 A 不同的路径/目录名，仍按同步标识配对，不错位 |
| P0-18 | 设置持久化 | 并发/扫描间隔重启后保留并生效；设备名无入口时记观察项 |
| P0-19 | 关网页不断同步 | 不启动任何 UI 客户端，直接改目录仍同步 |
| P0-20 | 界面走查 | 各页面无空白、无 `[object Object]`、无未捕获报错；设置/更新弹窗可用 |
| P0-21 | 数据安全核对 | 真实目录指纹前后；命令行只指向 `.runtime/` |
| P0-22 | 清理与端口 | 按 PID 停止；无残留；端口释放；临时目录清理 |
| P0-23 | 规则变更不删除 | 新加忽略/超限/读不到/符号链接 → 只跳过，不向对端传播删除 |
| P0-24 | 忽略语法 | `!` 例外在前、前导 `/` 锚定、`.lansyncignore` 生效，目录规则覆盖子文件 |
| P0-25 | 冲突与回收 | 同文件冲突上限 10；传播删除在 `trash/` 30 天内可恢复 |
| P0-26 | 共享授权 | 未勾选不同步；勾选后对方收到邀请；接受后同步；拒绝后不同步且邀请消失；取消勾选传播撤销 |
| P0-27 | 删除后恢复 | 删除传播后，从回收区恢复 → 两端都恢复且多轮后仍存活；恢复后再次删除仍正常传播；手动把回收区文件复制回目录（模拟 Windows 回收站恢复）→ 同样恢复且不被二次删除；恢复接口拒绝覆盖已有同名文件 |

### P1（发版前）

P1-01 24MB+ 分块校验 · P1-02 多文件夹不串 · P1-03 部分设备勾选 · P1-04 手动对端 `127.0.0.1:18788` · P1-05 超限跳过 · P1-06 占用文件退避重试 · P1-07 目录重命名一致 · P1-08 1000×1KB 全同步 · P1-09 conflicts 解决不丢数据 · P1-10 update/check 只读 · P1-11 协议垃圾字节不崩 · P1-12 端口被占报错可读 · P1-13 只读目录错误可读 · P1-14 墓碑过期清理 · P1-15 令牌/配对码不明文 · P1-16 路径穿越不写出共享根 · P1-17 exe 前后哈希一致。

### P2（体验/边界）

P2-01 托盘（需桌面会话）· P2-02 桌面图标只建一次 · P2-03 配对码复制/粘贴后弹窗关闭 · P2-04 空状态/主题/窄窗不重叠 · P2-05 日志脱敏 · P2-06 空闲 5 分钟内存 CPU · P2-07 favicon 书签 · P2-08 快捷键/拖拽 · P2-09 日志轮转不膨胀 · P2-10 5000 文件首扫耗时。

> 无桌面会话或涉及系统级注册时标「未覆盖」，不能算通过。

### 已知缺陷与限制（1.0.0）

- 目录删除/重命名通过协议 v2 的目录清单传播；非空目录仍不会被删（文件先同步、空目录后清）。
- 多设备并发按文件夹会话串行（协议 v3+），所有现行对端均支持；同步会话占用文件夹期间后台扫描会跳过后在会话结束时补扫。
- 握手已升级为签名 transcript（`signed-v2`）：**两端必须使用同一版本**；旧版未签名握手会被明确拒绝，不再静默降级。旧配置首次升级会在首次合法握手时自动绑定已授权设备的公钥（TOFU 一次）。
- 服务安装会显式收紧数据目录与程序目录 ACL（SYSTEM/Administrators 完全控制、普通用户只读执行、带 `PROTECTED_DACL_SECURITY_INFORMATION` 禁用继承），阻止同机普通用户替换 exe/配置；ACL 应用/恢复由单测在 `.runtime/tmp` 临时目录实测。真实服务注册仍需管理员手动执行。
- 冲突裁决基于 mtime，不维护版本向量；极端时钟异常退化为内容字典序。多机建议开启自动对时。
- 删除后恢复：用界面的「回收区」恢复最稳妥（会刷新时间并推给对端）。若从 Windows 回收站手动放回，本版本也能识别并恢复；两端同版本时直接收敛。
- 恢复保护窗口为 10 分钟：期间对端基于旧墓碑的删除请求会被拒绝；恢复之后对方重新发起的删除不受影响。
- 设备离线超过墓碑保留期（默认 30 天）后重新加入，期间被删除的文件可能被带回。
- 文件夹默认不授权任何设备：发起方勾选设备后，接收方必须接受共享邀请才会同步；取消勾选会通知对方撤销。
- 目录同步只传播“存在/不存在”，不同步目录权限与时间戳。
- 主题在「设置」里选择跟随系统/浅色/深色，保存后立即生效；跟随系统时运行中切换系统深浅色会即时刷新。弹窗里的滚动条/系统消息框仍是 Windows 原生样式。
- 界面为 WebView2 内嵌窗口（现代 Web 前端）：左侧导航 + 卡片布局 + 深浅色主题 + 实时进度；窗口关闭/最小化进托盘（轻量模式关窗销毁 WebView2 释放约 390MB，点托盘重建）。界面测试钩子：`LANSYNC_TEST_THEME=dark|light`、`LANSYNC_TEST_PAGE`、`LANSYNC_TEST_KEEP_TRAY=1`、`LANSYNC_TEST_DIR`（JS 注入框架），均仅 debug 构建启用。
- 自动更新：旧进程在收到退出请求时投递 WM_CLOSE；即使弹窗打开，退出请求也会传回主消息循环，不再产生无窗口僵尸进程。更新脚本等待旧进程真正退出（最多 90 秒），超时则取消且不修改任何程序文件；同时替换 `WebView2Loader.dll`（失败一并回滚）；新版本启动后用 `/api/hello` 校验版本、设备标识后才报成功并清理 `lan-sync.exe.old`，失败自动回滚旧版；失败原因在重启后的实例以原生提示框告知（一次性消费 `apply-status.json`，`done=false` 中间状态不会误报）。
- 服务：`sc stop`/更新脚本停止服务现在经 HandlerEx 的 `dwControl` 正确触发优雅退出（并接受关机控制）；服务启动早期失败写入 `data\logs\bootstrap.log` 与 `data\logs\service-start-error.txt`，`start` 命令报错会附带该原因。真实服务注册仍需管理员手动执行。
- 显示与会话安全限制：进程只声明 system-DPI-aware（无 Per-Monitor V2 / `WM_DPICHANGED`），混合 DPI 多显示器下拖到非主屏时窗口整体位图缩放；会话密钥由配对码（长期 PSK）+ 握手 nonce 经 HKDF 派生，不使用临时 DH，无前向保密（配对码泄露可解密历史录制的流量）。
- 进程线程总数包含 Windows 输入法/DWM/GDI 等系统线程（有窗口时明显更多）；程序自有常驻线程为 7（窗口）/6（headless）。
- 无 CI；桌面交互需桌面会话；真多机需用户批准。
- 每轮记录：`.runtime/runs/<YYYYMMDD-HHMM>-<scope>/`（`run.json`、`report.md`、`evidence/`、`logs/`）；`audit.py` 门禁脚本已随原 workspace-standards 移除，不再跑自动门禁，改为按清单手动核对并在报告写明（报告第一行写明被测版本）。
- 回收区永久删除/清空不可通过回收区撤销（UI 有二次确认）；旧配置导入保留本机 `ui_token`/端口，只覆盖设备、配对码、共享文件夹、忽略规则等用户配置。

## 构建与发版

- 构建：`dev\lansync-rs\scripts\build.ps1` → `dist\lan-sync.exe`、`dist\WebView2Loader.dll`、两行 `dist\SHA256SUMS.txt`、`dist\lan-sync-portable-<版本>.zip`（含 exe+DLL+校验）。
- 发版：升 `Cargo.toml` 版本 → 同步 `CHANGELOG.md` / `README.md` / `AGENTS.md` → 提交 → 构建 → tag `v<版本>` → push → GitHub Release 上传产物。
- Release 资产：便携 zip + **裸 `lan-sync.exe`** + **`WebView2Loader.dll`** + `SHA256SUMS.txt`（四资产）。
  裸 exe 是自动更新所必需（`updater::resolve_assets` 按 `.exe` 资产名查找，zip 不认）；`WebView2Loader.dll` 随 exe 一并解析/下载/替换；
  zip 供新用户下载。缺裸 exe 时老版本永远检测不到新版本。
- 发版后把当前对话改名为 `lan-sync v<版本>`。

## 同步行为与红线

- 开发改动只落在 `dev/lansync-rs/`，构建产物输出到 `dist/`；测试运行时产物只写 `.runtime/`。
- **绝不改动 / 覆盖 / 移动 / 删除在用版**（exe、快捷方式、服务、数据目录）。用户自己升级。
- 测试需要真实数据时，只读复制快照到 `.runtime/cache/`，用完清理，不得写回。
- 不变量：两次扫描才落墓碑（文件与目录同规则）；删除前双 hash 复核；删除先入 `trash/`；覆盖前先隔离冲突副本；冲突上限 10；原子写 + mtime；忽略规则 first-match-wins；目录删除只调用非递归 `remove_dir`，非空目录永不删。
- 文件落点：产品正常运行时所有生成文件都只写在 `<exe 所在目录>\data\` 下，不写系统目录/下载目录/临时目录，不在桌面自动创建快捷方式（仅设置里「放到桌面」/`shortcut` 命令显式创建）；SQLite `temp_store=MEMORY`。