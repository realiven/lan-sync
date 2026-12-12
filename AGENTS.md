# LanSync · 项目说明

## 项目身份

- slug: `lan-sync`
- display_name: `LanSync`（仅用于界面标题、托盘、日志、文档正文）
- exe: `lan-sync.exe`
- dev_exe: `lan-sync-dev.exe`（需要独立开发版入口时使用；日常直接运行 `target/debug/lan-sync.exe`）
- repo: `realiven/lan-sync`
- package_name: `lansync`（Rust crate 名；受标识符规则限制不能用连字符）
- conversation: `lan-sync vX.Y.Z`

### 兼容名与固定名

- **兼容 exe 名 `LanSync.exe`**：发布版规范名为 `lan-sync.exe`；Release 同时提供 `LanSync.exe`（同字节副本），`SHA256SUMS.txt` 含新旧两行；更新器按“当前运行的文件名”取对应资产。
- **Windows 服务名 / 登录自启注册名 `LanSync`**：用于服务管理器与自启项识别。
- **数据目录**：用户 `%LOCALAPPDATA%\LanSync` / 服务 `C:\ProgramData\LanSync`。

## 目录约定

- `dev/lansync-rs/`：Rust 源码、单元测试、构建脚本、内嵌前端资源（唯一源码区）
- `.runtime/`：测试运行时根（`runs/ cache/ tmp/`），已 `.gitignore`；所有测试数据、报告、截图只放这里
- `dist/`：构建产物（已 `.gitignore`，不入库）
- 在用版在 `D:\apps-portable\lan-sync\`，**与本工作区物理分离，绝不改动**；升级由用户自己操作
- **项目根不设 `test/`，也不设 `TEST-PROMPT.md`**：Rust 单测源码在 `dev/lansync-rs/src/**/tests`，入库维护；测试规则即本文件

项目分类与目录规则以 `D:\Backup\Documents\agent-workspace\workspace-standards\STANDARD.md`（v4.1，A 类软件项目）为唯一来源；本文件只写项目事实与专属规则，通用部分一律引用标准。

## 测试要点（本文件即测试规则，无需另发提示词）

> 通用规则（角色、红线、隔离语义、L0–L2/LR、S0–S3、记录格式、完成定义、门禁）以 `workspace-standards/STANDARD.md` 为准，本节只补项目专属内容。

| 项 | 值 |
|---|---|
| 测试对象 | 开发版：`dist/lan-sync.exe` 拷贝到 `.runtime/cache/` 后启动 ｜ 发布件：Release 便携包 ｜ 在用版：`D:\apps-portable\lan-sync\`（只读，不启动） |
| 启动方式 | 复制 `dist/lan-sync.exe` → `.runtime/cache/<副本>/lan-sync-test.exe`（连同 `WebView2Loader.dll`），带 `--data-dir <测试目录> --no-tray --no-browser --no-discovery`，测试端口 `18787/18788/18789`（备用 `18797/18798/18799`），绝不直接启动 `dist/` 原件 |
| 最小回归 | `cd dev/lansync-rs && cargo test`；`./target/debug/lan-sync.exe selftest --workdir <项目根>/.runtime/tmp/selftest` |
| 重点用例 | P0-01…P0-25（每次必覆盖，见下表）；发版前加 P1；界面专项加 P2 |
| 项目基线 | 版本 `1.0.0`（2026-12-12）：单测 80/80、selftest 16/16、demo 45s/24MB 收敛、两 exe 同哈希 |

### 项目事实

| 项 | 值 |
|---|---|
| 源码 | `dev/lansync-rs/src/`（Rust 2021，crate `lansync`） |
| 单测 | `cargo test`（模块内 `#[cfg(test)]`，当前 80 项） |
| 构建 | `dev/lansync-rs/scripts/build.ps1` → `dist/lan-sync.exe`、`dist/LanSync.exe`、`dist/WebView2Loader.dll`、`dist/SHA256SUMS.txt`（三行）、`dist/lan-sync-portable-<版本>.zip` |
| 工具链 | 仅 `x86_64-pc-windows-gnu`；无 MSVC、无 NSIS；SQLite 动态加载 `winsqlite3.dll`，不需要 C 编译器 |
| 端口 | 产品 `127.0.0.1:8787`、同步 `8788`、发现 `8789`；测试用 `18787/18788/18789` |
| 数据目录 | 真实：用户 `%LOCALAPPDATA%\LanSync` / 服务 `C:\ProgramData\LanSync`；测试只写 `.runtime/cache/` |
| 版本来源 | `dev/lansync-rs/Cargo.toml` 单一来源；`/api/state` 用 `env!("CARGO_PKG_VERSION")`；`CHANGELOG.md` 同步记录 |
| 仓库 | `realiven/lan-sync`；**无 CI，全部验证必须本地完成** |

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
cd dev/lansync-rs && cargo test && cargo build
```

端口配置（ASCII，无 BOM）：`{"sync_port":18788,"ui_port":18787,"multicast_port":18789,"discovery_enabled":false}`。

端口被占用：测试副本则换备用端口（不杀）；`lan-sync`/`LanSync` 则停手换端口并记录；其他程序也换。URL/配置/命令同步改；不占用 `8787/8788/8789`。

进程管理：

```powershell
$p = Start-Process -FilePath "$run\lan-sync-test.exe" -WorkingDirectory $run -PassThru -ArgumentList `
  'run','--data-dir',$data,'--no-tray','--no-browser','--no-discovery'
$p.Id | Set-Content "$run\pid.txt"
# 结束前核对 ProcessName -eq 'lan-sync-test'，再 taskkill /PID $testPid /T /F；勿用 $pid 作变量名
```

exe 冒烟：拷贝 `dist/lan-sync.exe` + `dist/WebView2Loader.dll` → `.runtime/cache/exe-smoke/`，记录 SHA256；验证版本、无令牌 401、正确令牌 200、静态/favicon 200、单实例、退出干净、副本哈希不变、日志无令牌/口令。

数据快照（仅专项要求时，只读）：从 `%LOCALAPPDATA%\LanSync`（服务模式 `C:\ProgramData\LanSync`）只复制 `config.json`、`state.db` 到 `.runtime/cache/data-snapshot/`；`state.db` 被占用则改用空数据。不复制日志/更新/锁文件与共享内容；不写回；用完删除；报告注明来源/时间/清单。

### P0（每次必覆盖）

| ID | 场景 | 要点 / 预期 |
|---|---|---|
| P0-01 | 产物完整性 | exe 双名 + `WebView2Loader.dll` + `SHA256SUMS.txt` 齐全且匹配；两 exe 同字节；便携 zip 可解压 |
| P0-02 | 版本一致 | `Cargo.toml` / `CHANGELOG.md` / `/api/state` 三处一致 |
| P0-03 | 单元测试 | `cd dev/lansync-rs && cargo test`：0 失败 0 错误（当前 80） |
| P0-04 | 端到端自检 | `selftest` 全 PASS、退出码 0（当前 16 项） |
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
| P0-17 | 同名文件夹不同路径 | 目录 basename 生成同一 folder id，自动配对，不错位 |
| P0-18 | 设置持久化 | 并发/扫描间隔重启后保留并生效；设备名无入口时记观察项 |
| P0-19 | 关网页不断同步 | 不启动任何 UI 客户端，直接改目录仍同步 |
| P0-20 | 界面走查 | 各页面无空白、无 `[object Object]`、无未捕获报错；设置/更新弹窗可用 |
| P0-21 | 数据安全核对 | 真实目录指纹前后；命令行只指向 `.runtime/` |
| P0-22 | 清理与端口 | 按 PID 停止；无残留；端口释放；临时目录清理 |
| P0-23 | 规则变更不删除 | 新加忽略/超限/读不到/符号链接 → 只跳过，不向对端传播删除 |
| P0-24 | 忽略语法 | `!` 例外在前、前导 `/` 锚定、`.lansyncignore` 生效，目录规则覆盖子文件 |
| P0-25 | 冲突与回收 | 同文件冲突上限 10；传播删除在 `trash/` 30 天内可恢复 |

### P1（发版前）

P1-01 24MB+ 分块校验 · P1-02 多文件夹不串 · P1-03 部分设备勾选 · P1-04 手动对端 `127.0.0.1:18788` · P1-05 超限跳过 · P1-06 占用文件退避重试 · P1-07 目录重命名一致 · P1-08 1000×1KB 全同步 · P1-09 conflicts 解决不丢数据 · P1-10 update/check 只读 · P1-11 协议垃圾字节不崩 · P1-12 端口被占报错可读 · P1-13 只读目录错误可读 · P1-14 墓碑过期清理 · P1-15 令牌/配对码不明文 · P1-16 路径穿越不写出共享根 · P1-17 exe 前后哈希一致。

### P2（体验/边界）

P2-01 托盘（需桌面会话）· P2-02 桌面图标只建一次 · P2-03 配对码复制/粘贴后弹窗关闭 · P2-04 空状态/主题/窄窗不重叠 · P2-05 日志脱敏 · P2-06 空闲 5 分钟内存 CPU · P2-07 favicon 书签 · P2-08 快捷键/拖拽 · P2-09 日志轮转不膨胀 · P2-10 5000 文件首扫耗时。

> 无桌面会话或涉及系统级注册时标「未覆盖」，不能算通过。

### 已知缺陷与限制（1.0.0）

- **BUG-02 未修**：目录删除/重命名后对端残留空目录（修复需在协议里同步目录清单）。
- 无 CI；桌面交互需桌面会话；真多机需用户批准。
- 每轮记录：`.runtime/runs/<YYYYMMDD-HHMM>-<scope>/`（`run.json`、`report.md`、`evidence/`、`logs/`），收尾跑 `audit.py` 门禁，报告含「门禁」节。

## 构建与发版

- 构建：`dev\lansync-rs\scripts\build.ps1` → `dist\lan-sync.exe`、`dist\LanSync.exe`、`dist\WebView2Loader.dll`、三行 `dist\SHA256SUMS.txt`、`dist\lan-sync-portable-<版本>.zip`。
- 发版：升 `Cargo.toml` 版本 → 同步 `CHANGELOG.md` / `README.md` / `AGENTS.md` → 提交 → 构建 → tag `v<版本>` → push → GitHub Release 上传产物。
- Release 资产：便携 zip + `SHA256SUMS.txt`（裸 exe 不入 Release，用户从便携包获取）。
- 发版后把当前对话改名为 `lan-sync v<版本>`。

## 同步行为与红线

- 开发改动只落在 `dev/lansync-rs/`，构建产物输出到 `dist/`；测试运行时产物只写 `.runtime/`。
- **绝不改动 / 覆盖 / 移动 / 删除在用版**（exe、快捷方式、服务、数据目录）。用户自己升级。
- 测试需要真实数据时，只读复制快照到 `.runtime/cache/`，用完清理，不得写回。
- 不变量：两次扫描才落墓碑；删除前双 hash 复核；删除先入 `trash/`；覆盖前先隔离冲突副本；冲突上限 10；原子写 + mtime；忽略规则 first-match-wins。