#!/usr/bin/env python3
"""把 LanSync 发布产物同步到 Gitee 发行版（国内备用更新通道），并做匿名下载 SHA-256 核验。

要点：
- 纯标准库、直连 Gitee（忽略环境变量代理，避免残留代理把国内请求导到死端口）。
- 令牌只从 --token-file 指定的本地文件或环境变量 GITEE_TOKEN 读取，不写日志、不进 URL。
- 上传完成后做「不带令牌的匿名公网下载」并核对字节数/SHA-256，确认外部真能下到才算成功。
- 配额保护：Gitee 免费仓附件总量上限 1GB（单文件 100MB）。默认保留最新 --keep 个 Release
  的自定义附件（默认 10），更早的只删除附件，保留 Release 页面与 Git tag 不动。
- 本脚本不执行任何 git 命令，不改本地仓库，不触碰 GitHub Release。

上传文件（都在 --dir 目录，默认项目根 dist/）：
  lan-sync.exe、WebView2Loader.dll、SHA256SUMS.txt、lan-sync-portable-<version>.zip

用法示例：
  python scripts/sync_gitee_release.py --repo realiven/lan-sync --version 1.0.13 ^
      --token-file ../../../../gitee_token.txt
仅查看计划（--dry-run 可不填令牌）：
  python scripts/sync_gitee_release.py --repo realiven/lan-sync --version 1.0.13 --dry-run
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

ROOT = Path(__file__).resolve().parent.parent
PROJECT = ROOT.parent.parent

API_ROOT = "https://gitee.com/api/v5"
UA = "lansync-gitee-release/1.0"
# Gitee API 一律直连（忽略环境变量代理，防止代理没开时 Gitee 请求也被导到死端口）。
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class GiteeError(RuntimeError):
    def __init__(self, status: int, message: str, path: str):
        super().__init__(f"Gitee API HTTP {status}（{path}）：{message}")
        self.status = status
        self.message = message
        self.path = path


RETRIABLE_STATUS = {429, 500, 502, 503, 504}


def is_retriable_status(status: int) -> bool:
    return status in RETRIABLE_STATUS


def http_json(method: str, path: str, token: str | None = None, fields: dict | None = None, timeout: int = 30, retries: int = 3):
    """带有限重试的 JSON 请求：429/5xx/网络超时自动退避重试；401/403/404 等确定性错误立即返回。"""
    url = f"{API_ROOT}{path}"
    body = None
    headers = {"User-Agent": UA}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if fields is not None:
        body = urllib.parse.urlencode(fields).encode("utf-8")
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    last_err: Exception | None = None
    for attempt in range(1, max(1, retries) + 1):
        req = urllib.request.Request(url, data=body, headers=headers, method=method)
        try:
            with OPENER.open(req, timeout=timeout) as resp:
                raw = resp.read()
                if not raw:
                    return None
                return json.loads(raw.decode("utf-8"))
        except urllib.error.HTTPError as e:
            raw = e.read(8192)
            msg = raw.decode("utf-8", errors="replace")[:300]
            try:
                j = json.loads(raw.decode("utf-8"))
                if isinstance(j, dict) and j.get("message"):
                    msg = str(j["message"])[:300]
            except Exception:
                pass
            err = GiteeError(e.code, msg, path)
            if not is_retriable_status(e.code) or attempt >= retries:
                raise err from None
            last_err = err
        except (urllib.error.URLError, TimeoutError, OSError) as e:
            last_err = RuntimeError(f"无法连接 Gitee（{e}），请检查本机网络")
            if attempt >= retries:
                raise last_err from None
        wait = min(8.0, 1.5 * attempt)
        print(f"  [重试] Gitee API {method} {path} 第 {attempt}/{retries} 次未成功，{wait:.1f}s 后重试…", file=sys.stderr, flush=True)
        time.sleep(wait)
    raise last_err if last_err else RuntimeError(f"请求失败：{path}")


def upload_multipart(path: str, token: str, file_path: Path, timeout: int = 600) -> dict:
    """上传附件：POST /releases/{id}/attach_files，multipart 字段 access_token + file（令牌只在请求体，不进 URL）。"""
    boundary = f"----lansyncgitee{uuid.uuid4().hex}"
    head = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="access_token"\r\n\r\n'
        f"{token}\r\n"
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="file"; filename="'
    ).encode("ascii")
    name_bytes = file_path.name.encode("utf-8") + b'"\r\nContent-Type: application/octet-stream\r\n\r\n'
    tail = f"\r\n--{boundary}--\r\n".encode("ascii")

    # 单文件最大 100MB 由 Gitee 限制；LanSync 产物每版约 6MB，读入内存拼 multipart 有界且简单。
    payload = head + name_bytes + file_path.read_bytes() + tail

    url = f"{API_ROOT}{path}"
    req = urllib.request.Request(
        url,
        data=payload,
        headers={
            "User-Agent": UA,
            "Authorization": f"Bearer {token}",
            "Content-Type": f"multipart/form-data; boundary={boundary}",
            "Content-Length": str(len(payload)),
        },
        method="POST",
    )
    try:
        with OPENER.open(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8") or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read(8192)
        msg = raw.decode("utf-8", errors="replace")[:300]
        try:
            j = json.loads(raw.decode("utf-8"))
            if isinstance(j, dict) and j.get("message"):
                msg = str(j["message"])[:300]
            else:
                pass
        except Exception:
            pass
        raise GiteeError(e.code, msg, path) from None


def _stream_download_once(url: str, dest: Path, stall_secs: int = 30, total_secs: int = 240) -> tuple[int, str]:
    """单次流式下载到本地临时文件：边读边算 SHA-256 不整包驻留内存；无新字节 stall_secs 判停滞。"""
    req = urllib.request.Request(url, headers={"User-Agent": UA}, method="GET")
    hasher = hashlib.sha256()
    total = 0
    started = time.monotonic()
    max_bytes = 256 * 1024 * 1024
    with OPENER.open(req, timeout=stall_secs) as resp:
        if resp.status != 200:
            raise RuntimeError(f"匿名下载返回 HTTP {resp.status}")
        with open(dest, "wb") as out:
            while True:
                if time.monotonic() - started > total_secs:
                    raise TimeoutError(f"匿名下载超过总时限 {total_secs}s（已收 {total} B）")
                chunk = resp.read(256 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise RuntimeError(f"匿名下载文件超过 256MB 安全上限：{url}")
                hasher.update(chunk)
                out.write(chunk)
            out.flush()
            os.fsync(out.fileno())
    return total, hasher.hexdigest()


def anon_download_verify(url: str, expected_sha: str, retries: int = 3, total_secs: int = 240) -> tuple[int, str]:
    """不带令牌的公网匿名下载核验：流式落盘算哈希，失败自动重试（默认共 3 次），不整包读入内存。"""
    work_dir = PROJECT / ".runtime" / "tmp" / "gitee-verify"
    work_dir.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix="anon-", suffix=".part", dir=str(work_dir))
    os.close(fd)
    tmp = Path(tmp_name)
    last_err: Exception | None = None
    try:
        for attempt in range(1, retries + 1):
            try:
                tmp.unlink(missing_ok=True)
                total, sha = _stream_download_once(url, tmp, stall_secs=30, total_secs=total_secs)
                if sha != expected_sha:
                    raise RuntimeError(f"内容哈希不一致（本地 {expected_sha[:16]}… vs 线上 {sha[:16]}…）")
                return total, sha
            except Exception as e:  # noqa: BLE001 - 统一给原因并有限重试
                last_err = e
                print(f"  [重试] 匿名下载核验第 {attempt}/{retries} 次未过：{type(e).__name__}: {e}", flush=True)
                if attempt < retries:
                    time.sleep(1.5 * attempt)
        raise RuntimeError(f"匿名公网下载核验连续 {retries} 次失败：{url}；最后错误：{last_err}")
    finally:
        tmp.unlink(missing_ok=True)


def sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def is_quota_error(err: Exception) -> bool:
    s = str(err)
    return ("配额" in s and "附件" in s) or ("文件大小已超出" in s) or ("100M" in s and "限制" in s)


def list_attachments(repo: str, release_id: int, token: str) -> list[dict]:
    out = http_json("GET", f"/repos/{repo}/releases/{release_id}/attach_files?per_page=100", token)
    return out if isinstance(out, list) else []


def list_releases(repo: str, token: str) -> list[dict]:
    all_items: list[dict] = []
    for page in range(1, 11):
        out = http_json("GET", f"/repos/{repo}/releases?per_page=100&page={page}", token)
        items = out if isinstance(out, list) else []
        all_items.extend(items)
        if len(items) < 100:
            break
    # 按创建时间倒序（最新在前），其次按 id 倒序保证确定性。
    all_items.sort(key=lambda r: (str(r.get("created_at") or ""), int(r.get("id") or 0)), reverse=True)
    return all_items


def prune_old_attachments(
    repo: str,
    token: str,
    keep: int,
    protect_release_id: int,
    dry_run: bool = False,
    extra_aggressive: bool = False,
) -> int:
    """只删自定义二进制附件（attach_files），绝不删 Release 页面、绝不删 Git tag。返回删除的附件数。"""
    if keep <= 0:
        return 0
    releases = [r for r in list_releases(repo, token) if not r.get("prerelease")]
    removed = 0
    # keep 语义：保留最新 keep 个非预览 Release 的附件；extra_aggressive 时（配额报错救急）只额外保住当前新 Release。
    protected_ids = {protect_release_id}
    if not extra_aggressive:
        for r in releases[:keep]:
            protected_ids.add(int(r["id"]))
    for r in releases:
        rid = int(r["id"])
        if rid in protected_ids:
            continue
        attachments = list_attachments(repo, rid, token)
        for a in attachments:
            aid = int(a["id"])
            name = a.get("name") or f"attachment-{aid}"
            if dry_run:
                print(f"  [dry-run] 将删除老版本附件：release #{rid} 的 {name}")
                removed += 1
                continue
            try:
                http_json(
                    "DELETE",
                    f"/repos/{repo}/releases/{rid}/attach_files/{aid}",
                    token,
                    timeout=30,
                )
                print(f"  已回收老附件以释放配额：{r.get('tag_name', rid)} / {name}")
                removed += 1
            except GiteeError as e:
                # 404 说明已被删或并发清理过，忽略；其余错误如实提示但不中断新版本已上传的成果。
                if e.status != 404:
                    print(f"  [警告] 删除旧附件 {name} 失败（可稍后重跑清理）：{e}", file=sys.stderr)
    return removed


def find_or_create_release(
    repo: str,
    tag: str,
    version: str,
    body_text: str,
    target_branch: str,
    token: str,
    dry_run: bool,
) -> tuple[int, bool]:
    """返回 (release_id, is_new)。dry_run 且尚不存在时返回 (-1, False)。"""
    try:
        rel = http_json("GET", f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag)}", token)
        if rel and rel.get("id"):
            return int(rel["id"]), False
    except GiteeError as e:
        if e.status != 404:
            raise
    if dry_run:
        return -1, True
    # 先建为 prerelease（预览版），避免上传中途 /releases/latest 已指向这个还不完整的发行版；
    # 等 4 个附件全部上传并匿名核验通过后再 PATCH 为正式版。
    payload = {
        "tag_name": tag,
        "name": f"LanSync v{version}",
        "body": body_text or f"LanSync v{version}（Gitee 备用更新源，与 GitHub Release 同一份产物）",
        "target_commitish": target_branch,
        "prerelease": "true",
    }
    try:
        rel = http_json("POST", f"/repos/{repo}/releases", token, fields=payload, timeout=60)
    except GiteeError as e:
        # 并发或远端已有同名 tag Release 时，幂等重查一次
        if e.status in (400, 422):
            try:
                rel = http_json("GET", f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag)}", token)
            except GiteeError:
                raise e from None
            if rel and rel.get("id"):
                return int(rel["id"]), False
        raise
    if not rel or not rel.get("id"):
        raise RuntimeError(f"Gitee 创建发行版未返回有效 id：{rel}")
    return int(rel["id"]), True


def set_release_prerelease(
    repo: str,
    release_id: int,
    tag: str,
    version: str,
    prerelease: bool,
    token: str,
    body_text: str = "",
) -> None:
    want = "true" if prerelease else "false"
    # Gitee PATCH /releases/{id} 要求 body 字段必填，漏传会报 400 "body is missing"。
    fields = {
        "tag_name": tag,
        "name": f"LanSync v{version}",
        "body": body_text or f"LanSync v{version}（Gitee 备用更新源，与 GitHub Release 同一份产物）",
        "prerelease": want,
    }
    http_json("PATCH", f"/repos/{repo}/releases/{release_id}", token, fields=fields, timeout=60)
    # 回读确认状态确实生效，绝不假称已隐藏/已发布。
    rel = http_json("GET", f"/repos/{repo}/releases/{release_id}", token, timeout=30)
    if isinstance(rel, dict) and "prerelease" in rel:
        actual = bool(rel.get("prerelease"))
        if actual != prerelease:
            raise RuntimeError(f"Gitee Release 预览状态设置未生效（期望 {want}，实际 {rel.get('prerelease')}）")


def upload_and_verify_one(
    repo: str,
    release_id: int,
    tag: str,
    f: Path,
    token: str,
    keep: int,
) -> int:
    """确保单个文件上传到指定 Release 且公网匿名下载 SHA-256 一致。返回核验到的字节数。

    - 超时/断连后重试前先查已有同名附件并匿名核验：若服务端其实已经传成功了，直接复用，不重复上传。
    - 重传失败不会把本地半成品视为完成；配额不足时自动回收更老版本附件。
    """
    local_sha = sha256_bytes(f.read_bytes())
    pub_url = (
        f"https://gitee.com/{repo}/releases/download/"
        f"{urllib.parse.quote(tag)}/{urllib.parse.quote(f.name)}"
    )
    last_err: Exception | None = None
    max_attempts = 4
    for attempt in range(1, max_attempts + 1):
        try:
            existing = list_attachments(repo, release_id, token)
            same = [a for a in existing if a.get("name") == f.name]
            if same and attempt > 1:
                try:
                    dl_len, _ = anon_download_verify(pub_url, local_sha, retries=1, total_secs=90)
                    print(f"  [OK] 重试前发现服务端已存在完整同名附件，直接复用：{f.name}（{dl_len:,} B）")
                    return dl_len
                except Exception:
                    pass  # 线上同名附件不完整或与本地不符，清掉重传
            for a in same:
                http_json(
                    "DELETE",
                    f"/repos/{repo}/releases/{release_id}/attach_files/{int(a['id'])}",
                    token,
                    timeout=60,
                )
            print(f"正在上传到 Gitee：{f.name}（第 {attempt}/{max_attempts} 次尝试）…", flush=True)
            upload_multipart(f"/repos/{repo}/releases/{release_id}/attach_files", token, f)
            dl_len, _ = anon_download_verify(pub_url, local_sha, retries=3, total_secs=240)
            print(f"  [OK] 匿名公网下载核验通过：{f.name}（{dl_len:,} B，SHA-256 一致）")
            return dl_len
        except GiteeError as e:
            last_err = e
            if is_quota_error(e) and attempt <= 3:
                print("遇到 Gitee 附件配额限制，自动回收更老版本二进制附件后重试…")
                prune_old_attachments(
                    repo, token, keep, protect_release_id=release_id,
                    dry_run=False, extra_aggressive=True,
                )
                time.sleep(2)
                continue
            if not is_retriable_status(e.status) or attempt >= max_attempts:
                raise
        except Exception as e:  # noqa: BLE001 - 超时/断连统一进入有限重试
            last_err = e
            if attempt >= max_attempts:
                break
        wait = min(10.0, 2.0 * attempt)
        print(f"  [重试] {f.name} 上传/核验第 {attempt} 次未成功：{last_err}；{wait:.0f}s 后重试…", file=sys.stderr, flush=True)
        time.sleep(wait)
    raise RuntimeError(f"{f.name} 连续 {max_attempts} 次上传/核验失败，最后错误：{last_err}")


def parse_checksums(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and len(parts[0]) == 64 and all(c in "0123456789abcdefABCDEF" for c in parts[0]):
            out[parts[-1].lstrip("*").lower()] = parts[0].lower()
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description="同步 LanSync 发布产物到 Gitee 发行版")
    ap.add_argument("--repo", default="realiven/lan-sync", help="Gitee 仓库 owner/name（默认 realiven/lan-sync）")
    ap.add_argument("--version", required=True, help="版本号（不带 v），例如 1.0.13")
    ap.add_argument("--dir", default=str(PROJECT / "dist"), help="发布产物目录（默认项目根 dist/）")
    ap.add_argument("--tag", default="", help="Gitee tag 名（默认 v<version>）")
    ap.add_argument("--notes", default="", help="可选的发行说明文本文件路径（UTF-8）")
    ap.add_argument("--token-file", default="", help="可选：从指定本地文件读取 Gitee 私人令牌（默认读环境变量 GITEE_TOKEN）")
    ap.add_argument("--keep", type=int, default=10, help="保留最新多少个 Gitee 发行版携带二进制附件（默认 10，0 表示不清理）")
    ap.add_argument("--dry-run", action="store_true", help="只打印将执行的计划与本地文件校验，不联网上传/不删任何附件")
    args = ap.parse_args()

    if "/" not in args.repo or args.repo.count("/") != 1 or ".." in args.repo:
        print("错误：--repo 必须是 owner/name 格式", file=sys.stderr)
        return 2
    if not args.version or not all(c.isalnum() or c in ".-_" for c in args.version):
        print("错误：--version 版本号格式非法", file=sys.stderr)
        return 2

    dist = Path(args.dir).resolve()
    exe = dist / "lan-sync.exe"
    dll = dist / "WebView2Loader.dll"
    sums_file = dist / "SHA256SUMS.txt"
    zip_path = dist / f"lan-sync-portable-{args.version}.zip"
    for p in (exe, dll, sums_file, zip_path):
        if not p.is_file():
            print(f"错误：找不到文件 {p}", file=sys.stderr)
            return 2

    # 上传前先核对 SHA256SUMS.txt 与本地 exe/DLL 字节一致，避免把不匹配的一套传到 Gitee。
    sums = parse_checksums(sums_file.read_text(encoding="utf-8"))
    for p in (exe, dll):
        actual = sha256_bytes(p.read_bytes())
        expected = sums.get(p.name.lower(), "")
        if actual != expected:
            print(f"错误：{p.name} 与 SHA256SUMS.txt 不一致（本地 {actual[:16]}…，清单 {expected[:16]}…）", file=sys.stderr)
            return 2

    token = ""
    if args.token_file:
        token = Path(args.token_file).read_text(encoding="utf-8-sig").strip()
    elif os.environ.get("GITEE_TOKEN"):
        token = os.environ["GITEE_TOKEN"].strip()
    if not token and not args.dry_run:
        print(
            "错误：缺少 GITEE_TOKEN 环境变量（私人令牌在 https://gitee.com/profile/personal_access_tokens 创建，勾选 projects 权限；令牌不入命令行参数防泄漏）",
            file=sys.stderr,
        )
        return 2

    tag = args.tag.strip() or f"v{args.version}"
    # 二进制先传、SHA256SUMS.txt 最后传：保证任何时刻对外可见的清单都不会落后于二进制；
    # 且全程处于 prerelease 隐藏态，全部核验通过才转正式版。
    upload_files = [exe, dll, zip_path, sums_file]

    print(f"目标 Gitee 仓库：{args.repo}，tag：{tag}，版本：v{args.version}，keep={args.keep}")
    for f in upload_files:
        print(f"  准备上传：{f.name}（{f.stat().st_size:,} B，SHA-256 {sha256_bytes(f.read_bytes())[:16]}…）")

    if args.dry_run:
        print("[dry-run] 仅计划展示结束，未执行任何网络写入。")
        return 0

    # 1) 检查仓库存在且公开（私有仓外部电脑无法匿名下载更新包！）
    repo_info = http_json("GET", f"/repos/{args.repo}", token)
    if not isinstance(repo_info, dict) or not repo_info.get("full_name"):
        print(f"错误：找不到 Gitee 仓库 {args.repo}", file=sys.stderr)
        return 1
    if repo_info.get("private") is True:
        print(
            "错误：该 Gitee 仓库当前是【私有】！外部电脑匿名下载更新包会失败。\n"
            "请先在 Gitee 网页「管理 → 仓库设置」把仓库转为【公开】后再运行。",
            file=sys.stderr,
        )
        return 3
    default_branch = str(repo_info.get("default_branch") or "main")

    # 2) 配额预防性回收（保护本次新 release 稍后另保）
    print("检查旧版本附件配额占用…")
    prune_old_attachments(args.repo, token, args.keep, protect_release_id=-1, dry_run=False)

    # 3) 幂等查找或创建 Release
    notes_body = Path(args.notes).read_text(encoding="utf-8") if args.notes else ""
    release_id, is_new = find_or_create_release(
        args.repo,
        tag,
        args.version,
        notes_body,
        default_branch,
        token,
        dry_run=False,
    )
    print(f"{'已创建' if is_new else '复用已有'} Gitee 发行版：id={release_id}（{tag}）")

    # 4) 上传期间锁定为 prerelease（新建时已带 prerelease=true，复用已有 Release 时也先隐藏），
    #    确保 /releases/latest 不会在附件半新半旧时就把客户端导到这个发行版。
    set_release_prerelease(args.repo, release_id, tag, args.version, True, token, notes_body)
    for f in upload_files:
        upload_and_verify_one(args.repo, release_id, tag, f, token, args.keep)

    # 5) 全部附件上传并匿名核验通过后才转为正式版，让客户端一次看到完整一致的发布。
    set_release_prerelease(args.repo, release_id, tag, args.version, False, token, notes_body)
    print(f"已发布为正式版（prerelease=false）：{tag}，4/4 附件匿名 SHA-256 核验通过。")

    # 6) 收尾配额整理（确保只保留最新 keep 个发行版的附件）
    if args.keep > 0:
        removed = prune_old_attachments(args.repo, token, args.keep, protect_release_id=release_id)
        if removed:
            print(f"已清理 {removed} 个超保留数量的历史附件（Release 页面与 Git tag 均保留未动）。")

    print(
        f"\nGitee 镜像同步完成："
        f"https://gitee.com/{args.repo}/releases/tag/{urllib.parse.quote(tag)}\n"
        f"客户端默认内置 Gitee 备用仓 {args.repo}；可用环境变量 LANSYNC_GITEE_REPO 覆盖或设为 off 关闭。"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
