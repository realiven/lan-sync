# LanSync · 项目说明

## 项目经验与历史笔记

- 当前版本与规则以本文件为准（现 v1.0.15）。项目专属记忆统一在 `D:\Backup\Documents\ai-workspace\space-memory\03-项目记忆\02-dev-lan-sync\`（2026-12-31 起由 ZCode 接管）：查记忆优先跑 `python "D:\Backup\Documents\ai-workspace\space-memory\08-工具\02-混合检索\记忆检索.py" "问题" --scope dev-lan-sync --top 5`，再按 `目录.md` 定位并现读命中 1–3 篇正文。
- 跨项目通用规则在 ZCode 全局 `C:\Users\impc\.zcode\AGENTS.md` 与长期记忆库 `02-全局记忆/目录.md`；本项目目录只放项目专属笔记，不放全局副本，也不依赖 DSH 插件自动注入。发版后会话改名用 ZCode 内置 `RenameSession`（`sessionId` 传环境变量 `ZCODE_SESSION_ID`）。
- 2026-12-18 从 Claude Code 迁入的旧快照已归档到 `D:\Backup\Documents\ai-workspace\space-memory\03-项目记忆\02-dev-lan-sync\02-归档\旧版资料-20261228.zip`（仅查历史，不作当前依据）。
- 接手进行中任务先看最新 `.runtime/runs/<最新>/HANDOFF.md`（若存在）；历史审计报告均在 `.runtime/runs/` 下。

## 项目身份

- slug: `lan-sync`
- display_name: `LanSync`（仅用于界面标题、托盘、日志、文档正文）
- exe: `lan-sync.exe`
- dev_exe: `lan-sync-dev.exe`（需要独立开发版入口时使用；日常直接运行 `target/debug/lan-sync.exe`）
- repo: `realiven/lan-sync`
- gitee 镜像仓: `realiven/lan-sync`（更新备用通道，`https://gitee.com/realiven/lan-sync`；见记忆《Gitee备用更新通道》）
- package_name: `lansync`（Rust crate 名；受标识符规则限制不能用连字符）
- conversation: `lan-sync vX.Y.Z`

### 兼容名与固定名

- **发布包含 `lan-sync.exe` + `WebView2Loader.dll`**：2026-12-20 起界面改为 WebView2 内嵌窗口，loader DLL 必须与 exe 同目录；不再提供 `LanSync.exe` 兼容副本，所有电脑按全新安装处理。WebView2 运行时缺失时自动回退系统浏览器（浏览器回退页 `/fallback`，完整前端在 `/`）。
- **Windows 服务名 / 登录自启注册名 `LanSync`**：用于服务管理器与自启项识别。
- **数据目录**：全部运行时文件只在程序目录 `data\` 下（`<exe 所在目录>\data`）：
  - `config.json`（设备名/配对码/共享文件夹/忽略规则/`theme`）、`state.db`（含 `-wal`/`-shm`）
  - `logs\`、`tmp\`（含 `resume\`）、`trash\`、`update\`、`exports\`、`webview\`（WebView2 用户数据/缓存）、`service-acl-backup.json`（仅服务安装收紧 ACL 期间存在于被收紧目录）
  - `lansync.lock`、`.native-window.json`、`.shortcut-created`、托盘/快捷方式图标缓存
  - 1.0.0 起**不再读取、不再迁移** `%LOCALAPPDATA%\LanSync` 或 `C:\ProgramData\LanSync`；旧版运行数据由用户清理，新版本不依赖系统目录。

## 目录约定

- `dev/lansync-rs/`：Rust 源码、单元测试、构建脚本、内嵌前端资源（唯一源码区）
- `.runtime/`：测试运行时根（`runs/ cache/ tmp/`），已 `.gitignore`；所有测试数据、报告、截图只放这里
- 在用版：用户当前便携版 `D:\apps-portable\lan-sync-portable\lan-sync.exe`（数据在 `data\`）；除非用户明确要求，**测试不启动、不改动、不写数据**，升级由用户自行完成
- `dist/`：构建产物（已 `.gitignore`，不入库）
- **项目根不设 `test/`，也不设 `TEST-PROMPT.md`**：Rust 单测内联在 `dev/lansync-rs/src/*.rs` 的 `#[cfg(test)] mod tests`（当前 34 个测试模块，无独立 `tests/` 目录），入库维护；测试规则即本文件

项目分类与目录/测试通用硬规则见全局 `AGENTS.md`「工作区与测试硬规则」；本文件只写项目事实与专属规则。

## 测试要点（本文件即测试规则，无需另发提示词）

> 通用规则（角色、红线、隔离语义、记录格式）见全局 `AGENTS.md`；本节只补项目专属内容。

| 项 | 值 |
|---|---|
| 测试对象 | 开发版：`target/release/lan-sync.exe` + `WebView2Loader.dll` 拷贝到 `.runtime/cache/` 后启动 ｜ 发布件：Release 便携包 ｜ 在用版：用户便携版（只读，不启动） |
| 启动方式 | 复制 `target/release/lan-sync.exe` 与 `WebView2Loader.dll` → `.runtime/cache/<副本>/lan-sync-test.exe`（DLL 必须同目录，否则界面回退浏览器），带 `--data-dir <测试目录> --no-tray --no-discovery`（只测同步/接口时再加 `--no-browser`；它会关闭 WebView2 窗口），测试端口 `18787/18788/18789`（备用 `18797/18798/18799`），绝不直接启动 `dist/` 原件 |
| 界面截图 | WebView2 界面用隐藏桌面 + `PrintWindow(hwnd,hdc,2)` 离屏截图（flag=2 即 PW_RENDERFULLCONTENT）。现成脚本 `.runtime/runs/20261229-audit-fixes/scripts/verify_ui_offscreen.py`（真 PrintWindow 截图 + JS 注入交互 + 双窗口配对 UI 测试；注意在 DPI=192/200% 机器上 Python 须先 `SetProcessDpiAwarenessContext(-4)` 再量 `GetWindowRect`，否则只截到窗口左上四分之一；Python 本身经 `run_offscreen.py` 在隐藏桌面拉起）。注意旧 `.runtime/runs/20261223-full-audit2/scripts/audit-ui.py` 只做隐藏桌面 + JS 读 DOM，**不保存截图**。debug 钩子 `LANSYNC_TEST_THEME=dark|light`、`LANSYNC_TEST_DIR` 仅 debug 构建启用。无头 Edge 在本环境卡住，不用 |
| 轻量模式 | 默认开启：关窗 drop WebView2（6 子进程退出、释放约 390MB），点托盘经 `EventLoopProxy` 重建；设置页 `lightweight_mode=false` 可关掉退回「关窗仅隐藏」。实测开窗 435MB→关窗 48MB→唤回 456MB（2026-12-20 历史实测；旧报告/脚本已清理）。离屏验证用 debug 钩子 `LANSYNC_TEST_KEEP_TRAY=1` 模拟托盘驻留，因隐藏桌面无 explorer 托盘会创建失败；按隐藏桌面 + 进程树采样验证 |
| 最小回归 | `cd dev/lansync-rs && cargo test`；`./target/debug/lan-sync.exe selftest --workdir <项目根>/.runtime/tmp/selftest` |
| 重点用例 | P0-01…P0-27（每次必覆盖，见下表）；发版前加 P1；界面专项加 P2 |
| 项目基线 | 版本 `1.0.15`（2026-12-31 发布，tag `v1.0.15`，Release 标题 `LanSync v1.0.15`，四资产：便携 zip + 裸 `lan-sync.exe` + `WebView2Loader.dll` + `SHA256SUMS.txt`）。主要变更：文件与配置防丢防崩（junction 重解析点跳过且云占位文件豁免、`validate_windows_relpath` 限长限层、`config.json` I/O 失败不 `.broken` 重建、原子保存、回收区同秒碰撞 `-N` 保原名与新版在前、跨卷回滚）；同步与配对加固（单文件夹故障不拖垮整轮、断连如实报错、业务活动时间看门狗不被心跳架空、P0-23 忽略与超限旧墓碑不外发、pull cancel 闭环、配对 `pair_inflight` 覆盖在途防忽略/错码作废与 300s TTL、口令与公钥同锁保存、直连核公钥、LS2 不误判公钥冲突、LS3 防洪）；HTTP 前置防护层（超大 CL 413、慢滴 10s 硬期限、走私拦截、Expect: 100-continue 正确处理）与 SSE（overflow 保留任务终态+前端对账、断开约 2s 释放名额、超限 429）；更新与 Gitee 加固（解析全程进度回调、loader 原哈希回滚核对、新实例 PID 核验、Gitee 隐藏态核验后发布）；桌面图标 `SHChangeNotify` 刷新、日志 2MB 轮转。发布产物（`dist/` 实测）：裸 `lan-sync.exe` 4,099,072 字节 SHA256 `53171efd8d9a22dd2276d67deab93228dce8ad1f6543663dc653e84442a180eb`；DLL 162,264 字节 SHA256 `28b898e4433291c969cd4f3bc46377b195527ad9138df2fa57243ceb6717a6b9`；便携 zip `lan-sync-portable-1.0.15.zip` 1,987,180 字节 SHA256 `8349626f6f5cbd29aff4e48bc0ad7f96cdd03584a972fd4825a188c9f6a8475f`；`SHA256SUMS.txt` 164 字节 SHA256 `f2bab6bf37b9e6120a9839d49abf2c07d418ea5eea063b86fcc827e195790e5e`。本地发版实测：单测 **279 通过（lib 276 + bin 3）/ 0 失败 / 5 ignored**、`selftest` **69/69**、`clippy --release` **0 error**（lib 59 warning）、`demo --duration 45` 通过、`dist/` 与 zip 冒烟 **23/23**、离屏 UI **18/18**；报告与原始日志 `.runtime/runs/20261231-1038-v1015-release/`。上一正式版 v1.0.14 报告 `.runtime/runs/20261230-1822-v1014-release/`；线上 Release 下载回算哈希与线上包冒烟结果见会话发版记录。

### 项目事实

| 项 | 值 |
|---|---|
| 源码 | `dev/lansync-rs/src/`（Rust 2021，crate `lansync`）；界面为 WebView2：`webui.rs`（窗口壳 + 轻量模式：关窗 drop WebView2、托盘经 EventLoopProxy 重建）、`assets/index.html|style.css|app.js`（前端，内嵌进 exe）、`web.rs` 静态路由 + 31 个 API、`memguard.rs`（内存守护）；后端同步内核/协议/更新器原样保留 |
| 单测 | `cargo test`（内联 `#[cfg(test)] mod tests`，当前 v1.0.14 基线 244 项通过 + 5 ignored：lib 242 通过 / 5 ignored + bin 2；ignored 里 2 项 Gitee 联网用例与本地更新 E2E 已单独跑通，其余 2 项旧联网用例未跑） |
| 构建 | `dev/lansync-rs/scripts/build.ps1` → `dist/lan-sync.exe`、`dist/WebView2Loader.dll`、`dist/SHA256SUMS.txt`（两行）、`dist/lan-sync-portable-<版本>.zip`（含 exe+DLL+校验）；`build.rs` 自动把 `assets/WebView2Loader.dll` 复制到 exe 同目录；**binutils 依赖 mingw 运行库**：`as.exe`/`dlltool.exe` 需要 `libintl-8.dll`、`libzstd.dll`、`libiconv-2.dll`，缺了在链接阶段报 `0xC0000135`，可从 `C:\Program Files\Git\ucrt64\bin` 复制进 `~/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/` |
| 工具链 | 仅 `x86_64-pc-windows-gnu`；无 MSVC、无 NSIS；SQLite 动态加载 `winsqlite3.dll`，不需要 C 编译器；WebView2 用 `wry 0.37 + tao 0.26`（本机缓存已验证可离线编译，导入库预生成无需 dlltool 动态生成） |
| 端口 | 产品 `127.0.0.1:8787`、同步 `8788`、发现 `8789`；测试用 `18787/18788/18789` |
| 数据目录 | 产品：`<exe 所在目录>\data`（全部运行时文件在程序目录内，不写系统目录/下载目录/临时目录）；1.0.0 起不读取/迁移 `%LOCALAPPDATA%\LanSync` / `C:\ProgramData\LanSync`；测试只写 `.runtime/cache/` 或 `--data-dir` 指定的 `.runtime/` 目录 |
| 版本来源 | `dev/lansync-rs/Cargo.toml` 单一来源；`/api/state` 用 `env!("CARGO_PKG_VERSION")`；`CHANGELOG.md` 同步记录 |
| 同步协议 | 当前最高 v5（文件 + 目录清单 + 文件夹会话互斥 + 共享邀请 + 分桶摘要 + 大文件块级续传/差分）。握手要求 `auth: signed-v2`：完整 hello/challenge transcript（含 `protocol_max`、文件夹、摘要、分桶摘要、`device_pub`、端口、nonce）经 HMAC-SHA256 绑定，并由每设备 ECDSA P-256 私钥签名（Windows CNG），会话密钥派生也混入 transcript；旧版未签名握手直接拒绝（不再是静默降级）。`config.json` 保存本机 `device_key` 与已授权设备的 `peer_keys`（device_id→公钥）；授权/待授权设备首次合法握手自动绑定公钥，之后同 device_id 但公钥不符一律拒绝；未授权陌生设备不写入绑定表。`folder_busy` 只发给 v3+，`share_*` 只发给 v4，`bucket_digests`/`buckets`/`blocks`/`push_need`/`pull_plan`/`pull_need` 只发给 v5。1.0.0 起清单条目追加可选第 5 项 `seen`、`delete` 追加可选 `deleted_at`；v5 对已有墓碑又出现在磁盘的文件一律按 `seen=false` 通告。冲突副本清理只删除本程序登记在台账中的副本，不误删用户同名的「冲突副本」文件。UDP 发现两种报文：`LS2` 用 `cluster_secret` 经 HKDF 派生密钥做 ChaCha20-Poly1305 加密+认证（线格式 `LS2 + 12B nonce + 密文`，含 `folders`，错误口令/篡改/旧格式明文报文忽略）；`LS3` 免密轻量包为**明文** `LS3 + 12B nonce + JSON`（含 `device_id`/`device_name`/`port`/`pub`/`ts`，不含口令和 `folders`，用于首次互相发现）——未签名发现包不得覆盖 `peer_keys` 已钉扎公钥或本机已记录的非空公钥（公钥冲突广播不改公钥/名称/主地址并节流记 WARNING）。**一键配对协议 `pv=2`**：发起方共享自身当前 `cluster_secret`（不重抽，接收方加入发起方群组，发起方已有设备不被顶掉；接入方会离开其原先不同口令的群组）；发起前一律 TCP `PAIR_HELLO` 直连核验公钥（与钉扎/已记录公钥不符拒绝并提示先「移除」旧记录）；签名 `ts` 一律整数秒（防 `serde_json` 未开 `float_roundtrip` 时浮点经 JSON 往返 1 ULP 漂移导致签名随机失败）；`request_hash`=SHA-256(全部已签名请求字段)，确认帧与拒绝帧都必须回签 `request_hash` 与 `to_device_id`；接收方 B 必须输入 A 屏幕显示的 6 位配对码（服务端常时比对，错满 5 次作废并签名发 `pair_reject` 通知 A 清等待，`reason` 也参与签名）；`PAIR_ACCEPT` 只用发起时 `SentPair.device_pub` 验签（绝不回退帧内 `pub` 或重读可变 `state.peers`）；`PAIR_REJECT` 必须验签通过才清 A 的等待；A 的 `sent_pair_requests` 视图下发 `sas`/`port` 供界面显示与匹配，B 的 `pair_requests` 视图**绝不返回 `sas`/`secret`**；15 秒内同对端连点幂等合并，超过 15 秒再次点击视为重发新码；旧版无 `pv` 配对帧直接拒绝并提示两端升级。断点文件 `<data_dir>\tmp\resume`，7 天清理 |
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
cd /d/Backup/Documents/ai-workspace/dev-lan-sync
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

exe 冒烟：拷贝 exe 与 `WebView2Loader.dll` → `.runtime/cache/exe-smoke/lan-sync-test.exe`（不直接启动 `dist/` 原件），记录 SHA256；验证版本、无令牌/错令牌/正确令牌 401/401/200、favicon 200、带令牌或 `?t=` 下发 Cookie 后静态页 200（无令牌时 `/` 等静态资源按安全设计返回 401）、单实例第二实例退出码 0、**真实 `/api/quit` 优雅退出（退出码 0，不用 `terminate` 冒充干净退出）**、重启验证锁释放、退出后端口释放、副本哈希不变、日志无令牌/口令。

数据快照（仅专项要求时，只读）：从在用版 `<exe 所在目录>\data` 只复制 `config.json`、`state.db` 到 `.runtime/cache/data-snapshot/`；`state.db` 被占用则改用空数据。不复制日志/更新/锁文件与共享内容；不写回；用完删除；报告注明来源/时间/清单。

### P0（每次必覆盖）

| ID | 场景 | 要点 / 预期 |
|---|---|---|
| P0-01 | 产物完整性 | `lan-sync.exe` + `SHA256SUMS.txt` 齐全且匹配；便携 zip 可解压 |
| P0-02 | 版本一致 | `Cargo.toml` / `CHANGELOG.md` / `/api/state` 三处一致 |
| P0-03 | 单元测试 | `cd dev/lansync-rs && cargo test`：0 失败 0 错误（当前 279 通过 + 5 ignored：lib 276 通过 / 5 ignored + bin 3） |
| P0-04 | 端到端自检 | `selftest` 全 PASS、退出码 0（当前 69 项，在原 61 项基础上增加三台不同初始口令无预置地址的一键配对多机组群、SAS 防泄露、错码拒绝、5 次锁死与签名清等待、正确码上线、加第三台不顶掉前机、真实文件收敛、冲突分页与筛选总数） |
| P0-05 | exe 冒烟 | 版本、`/api/state` 401/401/200、静态资源带令牌/`?t=` Cookie 200（无令牌静态 HTML/JS/CSS 401 属安全设计）、favicon 200、单实例第二实例退出码 0、真实 `/api/quit` 优雅退出码 0、副本哈希不变 |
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

P2-01 托盘（需桌面会话）· P2-02 桌面图标只建一次 · P2-03 6 位配对码输入确认与配对卡片自动消失（授权码已在 v1.0.10 移除展示） · P2-04 空状态/主题/窄窗不重叠 · P2-05 日志脱敏 · P2-06 空闲 5 分钟内存 CPU · P2-07 favicon 书签 · P2-08 快捷键/拖拽 · P2-09 日志轮转不膨胀 · P2-10 5000 文件首扫耗时。

> 无桌面会话或涉及系统级注册时标「未覆盖」，不能算通过。

### 已知缺陷与限制（v1.0.14）

- 目录删除/重命名通过协议 v2 的目录清单传播；非空目录仍不会被删（文件先同步、空目录后清）。
- 多设备并发按文件夹会话串行（协议 v3+），所有现行对端均支持；同步会话占用文件夹期间后台扫描会跳过后在会话结束时补扫。
- 握手为签名 transcript（`signed-v2`）且一键配对为 `pv=2`：**两端必须使用同一新版**；旧版未签名握手和旧版无 `pv` 的一键配对帧都会被明确拒绝并提示升级（不会静默降级或产生单边改口令），所以升级时必须几台一起升到新版。旧配置首次合法握手会在已授权设备上自动绑定公钥（TOFU 一次）。
- **一键配对组群规则**：谁发起配对，新设备就加入谁当前的群组（发起方 `cluster_secret` 不变、已有配对不被顶掉；接收方若原先属于其他口令的群组，接受邀请后会改口令加入发起方群组、离开原口令群组，界面文案已说明「加入同步群组」）。仍是全局统一 `cluster_secret`（一个进程加入一个口令群组），不做每对端独立口令表。
- **配对残留设计边界**：`LS3` 免密广播仍是明文（设备 ID/名称/端口/公钥对同网段可见，不含口令与文件夹清单；发现包不再覆盖已记录公钥）；配对协议仍可能遭同网段纯拒绝服务（如 ARP/洪水丢包），有签名与 `request_hash` 防护的是冒充与篡改而非网络层阻断；双方同一瞬间互相点配对并各自输对方码的双向并发交叉配对仍按请求队列处理（15 秒内同向连点已幂等合并）。`/api/state` 静态页与 API 都受令牌保护（静态资源无令牌返回 401 是有意设计）。
- 服务安装 ACL 分为两套模板：程序目录 `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)`（普通用户只读执行，不含秘密），数据目录 `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`（**普通用户不可读**，保护 `config.json` 私钥/口令/`ui_token`）；程序目录递归收紧时排除嵌套数据目录子树；数据目录位于 `Program Files` 子目录下也照常收紧（仅 `Program Files`/`ProgramData`/`Windows` 根本身判为系统根，数据目录为系统根本身或程序目录上级/同级时拒绝安装）。安装前把根目录及全部待收紧子项（深度 ≤8、跳过符号链接与备份文件）的 DACL 和 protected 标志写入 `service-acl-backup.json` 并落盘校验，备份失败不动 ACL；卸载/回滚子项先恢复、根目录后恢复并保留 protected/继承标志，检查每次 `SetNamedSecurityInfoW` 返回值，全部成功才删备份（失败保留备份并在 `uninstall()` 返回错误）。仍不备份/不恢复 owner；真实 SCM `install`/`uninstall` 全链路受红线未在本机注册实测，备份/收紧/递归恢复/失败保留备份均由单测在 `.runtime/tmp` 临时目录实测通过。
- 服务 worker 返回 `Err` 或 panic（`join` 为 `Err`）时向 SCM 报告 `SERVICE_STOPPED` 且退出码非零（`ERROR_SERVICE_SPECIFIC_ERROR`/specific 1），并开启 `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG` 让配置的 5/30/60s 失败重启生效；正常 `sc stop`/关机仍报 0 不触发重启。`memguard` 已加进程内原子幂等闸，在窗口 `run`、服务 worker、`run_headless` 三处统一启动（每进程仅一个守护线程）。会话线程池 worker 对单个任务 `catch_unwind`，单个任务 panic 不再永久杀死 worker。
- 冲突裁决基于 mtime，不维护版本向量；极端时钟异常退化为内容字典序。多机建议开启自动对时。
- 删除后恢复：用界面的「回收区」恢复最稳妥（会刷新时间并推给对端）。若从 Windows 回收站手动放回，本版本也能识别并恢复；两端同版本时直接收敛。
- 恢复保护窗口为 10 分钟：期间对端基于旧墓碑的删除请求会被拒绝；恢复之后对方重新发起的删除不受影响。
- 设备离线超过墓碑保留期（默认 30 天）后重新加入，期间被删除的文件可能被带回。
- 文件夹默认不授权任何设备：发起方勾选设备后，接收方必须接受共享邀请才会同步；取消勾选会通知对方撤销。
- 目录同步只传播“存在/不存在”，不同步目录权限与时间戳。
- 主题在「设置」里选择跟随系统/浅色/深色，保存后立即生效；跟随系统时运行中切换系统深浅色会即时刷新。弹窗里的滚动条/系统消息框仍是 Windows 原生样式。
- 界面为 WebView2 内嵌窗口（现代 Web 前端）：左侧导航 + 卡片布局 + 深浅色主题 + 实时进度；窗口关闭/最小化进托盘（轻量模式关窗销毁 WebView2 释放约 390MB，点托盘重建）。界面测试钩子：`LANSYNC_TEST_THEME=dark|light`、`LANSYNC_TEST_PAGE`、`LANSYNC_TEST_KEEP_TRAY=1`、`LANSYNC_TEST_DIR`（JS 注入框架），均仅 debug 构建启用。
- 自动更新：旧进程在收到退出请求时投递 WM_CLOSE；即使弹窗打开，退出请求也会传回主消息循环，不再产生无窗口僵尸进程。更新脚本等待旧进程真正退出（最多 90 秒），超时则取消且不修改任何程序文件；同时替换 `WebView2Loader.dll`（失败一并回滚）；新版本启动后用 `/api/hello` 校验版本、设备标识后才报成功并清理 `lan-sync.exe.old`，失败自动回滚旧版（回滚先停已启动的新进程，核对 exe 与备份哈希一致且 loader 恢复成功才报「已恢复旧版本」，否则如实报回滚未完全成功）；成功后刷新与当前 exe+DLL 匹配的两行 `SHA256SUMS.txt`（服务分支同样如此，服务启动轮询最多 18 秒而非固定 3 秒），`Finish` 时自删更新脚本 `.ps1`；启动后 5 秒与每 6 小时周期调用 `cleanup_stale_updates` 清理超期脚本（10 分钟）、下载包与 `WebView2Loader-*.dll` 临时包（24 小时）。失败原因在重启后的实例告知（一次性消费 `apply-status.json`）。
- 更新通道：GitHub 为主、Gitee 备用（`realiven/lan-sync`，`LANSYNC_GITEE_REPO` 可覆盖或 `off` 关闭）。Gitee 免费配额单附件 ≤100MB、全仓附件 ≤1GB；附件 CDN 忽略 Range、不支持断点续传/分段（整包下载）；Gitee API 匿名约 60 次/小时/IP，限流/失败时用 `/releases/latest` 网页跳转解析版本。Gitee 资产没有 digest/size，校验值一律取同版本 `SHA256SUMS.txt`，下载后必须 SHA256 一致才采用。
- 服务：`sc stop`/更新脚本停止服务现在经 HandlerEx 的 `dwControl` 正确触发优雅退出（并接受关机控制）；服务启动早期失败写入 `data\logs\bootstrap.log` 与 `data\logs\service-start-error.txt`，`start` 命令报错会附带该原因。真实服务注册仍需管理员手动执行。
- 界面与接口细节：`/api/conflicts` 支持 `limit`（默认 100，上限 5000）与 `offset`，`total` 与 `folder_id` 筛选口径一致；冲突页显示真实总数并支持「加载更多（100 条）」与标记处理后保持当前已加载条数刷新；历史页已打开时 SSE 只增量更新统计/计数/表格容器，不重建 `#histSearch`（保护焦点与输入法组词）；`sent_pair_requests` 视图含 `sas` 与 `port`，手动占位行按 IP:端口 或 device_id 匹配，等待期间显示对方已核验设备名与大号 6 位配对码并隐藏预配对握手报错。自动更新器本身不会给便携目录回填 v1.0.8 遗留的旧 `SHA256SUMS.txt`（新版更新成功后才会刷新）。
- 显示与会话安全限制：进程只声明 system-DPI-aware（无 Per-Monitor V2 / `WM_DPICHANGED`），混合 DPI 多显示器下拖到非主屏时窗口整体位图缩放；会话密钥由配对码（长期 PSK）+ 握手 nonce 经 HKDF 派生，不使用临时 DH，无前向保密（配对码泄露可解密历史录制的流量）。
- 进程线程总数包含 Windows 输入法/DWM/GDI 等系统线程（有窗口时明显更多）；程序自有常驻线程约 7（窗口/服务）/7（headless，本轮补齐幂等 `memguard` 后均含该守护线程）。
- 无 CI；桌面交互需桌面会话；真多机需用户批准。
- 每轮记录：`.runtime/runs/<YYYYMMDD-HHMM>-<scope>/`（`run.json`、`report.md`、`evidence/`、`logs/`）；`audit.py` 门禁脚本已随原 workspace-standards 移除，不再跑自动门禁，改为按清单手动核对并在报告写明（报告第一行写明被测版本）。
- 回收区永久删除/清空不可通过回收区撤销（UI 有二次确认）；旧配置导入保留本机 `ui_token`/端口，只覆盖设备、配对码、共享文件夹、忽略规则等用户配置。

## 构建与发版

- 构建：`dev\lansync-rs\scripts\build.ps1` → `dist\lan-sync.exe`、`dist\WebView2Loader.dll`、两行 `dist\SHA256SUMS.txt`、`dist\lan-sync-portable-<版本>.zip`（含 exe+DLL+校验）。
- 发版（每步先经用户确认，见全局 `AGENTS.md`）：升 `Cargo.toml` 版本 → 同步 `CHANGELOG.md` / `README.md` / `AGENTS.md` → 构建 → 提交/tag/push（`origin` 与 `gitee` 两个远端）→ GitHub Release 上传产物 → 跑 `scripts/sync_gitee_release.py --version <版本> --token-file <仓库外令牌文件>` 同步 Gitee 发行版（脚本会做匿名 SHA-256 核验）。
- Release 资产：便携 zip + **裸 `lan-sync.exe`** + **`WebView2Loader.dll`** + `SHA256SUMS.txt`（四资产）。
- Gitee 备用仓：`https://gitee.com/realiven/lan-sync`；本地远端 `gitee = git@gitee.com:realiven/lan-sync.git`；发版时 `git push gitee main --tags`，再 `python scripts/sync_gitee_release.py --repo realiven/lan-sync --version <版本> --token-file D:\Backup\Documents\ai-workspace\gitee_token.txt`。令牌只在仓库外文件，不入库、不进日志。
  裸 exe 是自动更新所必需（`updater::resolve_assets` 按 `.exe` 资产名查找，zip 不认）；`WebView2Loader.dll` 随 exe 一并解析/下载/替换；
  zip 供新用户下载。缺裸 exe 时老版本永远检测不到新版本。
- 发版后把当前对话改名为 `lan-sync v<版本>`。

## 同步行为与红线

- 开发改动只落在 `dev/lansync-rs/`，构建产物输出到 `dist/`；测试运行时产物只写 `.runtime/`。
- **绝不改动 / 覆盖 / 移动 / 删除在用版**（exe、快捷方式、服务、数据目录）。用户自己升级。
- 测试需要真实数据时，只读复制快照到 `.runtime/cache/`，用完清理，不得写回。
- 不变量：两次扫描才落墓碑（文件与目录同规则）；删除前双 hash 复核；删除先入 `trash/`；覆盖前先隔离冲突副本；冲突上限 10；原子写 + mtime；忽略规则 first-match-wins；目录删除只调用非递归 `remove_dir`，非空目录永不删。
- 文件落点：产品正常运行时所有生成文件都只写在 `<exe 所在目录>\data\` 下，不写系统目录/下载目录/临时目录，不在桌面自动创建快捷方式（仅设置里「放到桌面」/`shortcut` 命令显式创建）；SQLite `temp_store=MEMORY`。
