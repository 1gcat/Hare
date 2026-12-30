#!/usr/bin/env python3
"""通过 CNB 官方 OpenAPI（api.cnb.cool）将本地构建产物直传至 CNB Release 镜像。

仅使用 Python 标准库，不下载第三方预编译二进制；支持重复执行幂等覆盖同名附件。
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

CNB_API_BASE = "https://api.cnb.cool"
CNB_ACCEPT = "application/vnd.cnb.api+json"
MAX_RETRIES = 4


def cnb_api_request(
    method: str,
    url: str,
    token: str,
    payload: dict | None = None,
    expected_statuses: tuple[int, ...] = (200, 201),
    allow_not_found: bool = False,
) -> tuple[int, dict | None]:
    """调用 CNB OpenAPI 并在遇到瞬态网络/5xx 错误时执行指数退避重试。"""
    body_bytes = json.dumps(payload, ensure_ascii=False).encode("utf-8") if payload is not None else None
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": CNB_ACCEPT,
        "User-Agent": "Hare-Release-CI/1.0",
    }
    if body_bytes is not None:
        headers["Content-Type"] = "application/json"

    for attempt in range(1, MAX_RETRIES + 1):
        req = urllib.request.Request(url, data=body_bytes, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw = resp.read()
                data = json.loads(raw.decode("utf-8")) if raw.strip() else None
                if resp.status not in expected_statuses:
                    raise RuntimeError(f"CNB API {method} {url} 返回非预期状态 {resp.status}")
                return resp.status, data
        except urllib.error.HTTPError as err:
            err_body = err.read().decode("utf-8", errors="replace")
            if allow_not_found and err.code == 404:
                return 404, None
            if err.code >= 500 and attempt < MAX_RETRIES:
                wait = attempt * 4
                print(f"::warning::CNB API {method} {url} 返回 HTTP {err.code}，{wait}s 后重试 ({attempt}/{MAX_RETRIES})")
                time.sleep(wait)
                continue
            raise SystemExit(f"CNB API {method} {url} 失败 (HTTP {err.code}): {err_body}") from err
        except (urllib.error.URLError, TimeoutError, OSError, http.client.HTTPException) as err:
            if attempt < MAX_RETRIES:
                wait = attempt * 4
                print(f"::warning::CNB API {method} {url} 网络异常 ({err})，{wait}s 后重试 ({attempt}/{MAX_RETRIES})")
                time.sleep(wait)
                continue
            raise SystemExit(f"CNB API {method} {url} 网络失败: {err}") from err

    raise SystemExit(f"CNB API {method} {url} 超过最大重试次数")


def put_file_to_presigned_url(upload_url: str, file_path: Path) -> None:
    """将本地文件流式 PUT 到 CNB 返回的预签名对象存储地址（不附带 Bearer Token）。"""
    file_size = file_path.stat().st_size
    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(file_size),
    }

    for attempt in range(1, MAX_RETRIES + 1):
        try:
            with file_path.open("rb") as fh:
                req = urllib.request.Request(upload_url, data=fh, headers=headers, method="PUT")
                with urllib.request.urlopen(req, timeout=300) as resp:
                    if 200 <= resp.status < 300:
                        return
                    raise RuntimeError(f"预签名上传返回异常状态 HTTP {resp.status}")
        except (
            urllib.error.HTTPError,
            urllib.error.URLError,
            TimeoutError,
            OSError,
            http.client.HTTPException,
        ) as err:
            if attempt < MAX_RETRIES:
                wait = attempt * 5
                print(
                    f"::warning::上传 {file_path.name} 失败 ({err})，{wait}s 后重试 ({attempt}/{MAX_RETRIES})"
                )
                time.sleep(wait)
                continue
            raise SystemExit(f"上传附件 {file_path.name} 到预签名地址失败: {err}") from err


def ensure_release(
    repo: str,
    tag: str,
    target_branch: str,
    title: str,
    body: str,
    prerelease: bool,
    token: str,
) -> str:
    """幂等创建或更新 CNB Release，返回其 `release_id`。"""
    make_latest = "false" if prerelease else "true"
    encoded_tag = urllib.parse.quote(tag, safe="")
    get_url = f"{CNB_API_BASE}/{repo}/-/releases/tags/{encoded_tag}"
    status, existing = cnb_api_request(
        "GET",
        get_url,
        token,
        expected_statuses=(200,),
        allow_not_found=True,
    )

    if status == 200 and existing and existing.get("id"):
        release_id = str(existing["id"])
        print(f"CNB Release {tag} 已存在 (id={release_id})，更新标题与说明…")
        patch_url = f"{CNB_API_BASE}/{repo}/-/releases/{release_id}"
        cnb_api_request(
            "PATCH",
            patch_url,
            token,
            payload={
                "name": title,
                "body": body,
                "draft": False,
                "prerelease": prerelease,
                "make_latest": make_latest,
            },
            expected_statuses=(200,),
        )
        return release_id

    print(f"创建 CNB Release {tag} (target_commitish={target_branch}, make_latest={make_latest})…")
    post_url = f"{CNB_API_BASE}/{repo}/-/releases"
    _, created = cnb_api_request(
        "POST",
        post_url,
        token,
        payload={
            "tag_name": tag,
            "target_commitish": target_branch,
            "name": title,
            "body": body,
            "draft": False,
            "prerelease": prerelease,
            "make_latest": make_latest,
        },
        expected_statuses=(200, 201),
    )
    if not created or not created.get("id"):
        raise SystemExit(f"创建 CNB Release {tag} 成功但响应缺少 id 字段: {created}")
    return str(created["id"])


def upload_release_asset(repo: str, release_id: str, file_path: Path, token: str) -> None:
    """按 CNB 三步上传协议上传并确认单个 Release 附件（永久保留，允许覆盖同名附件）。"""
    size = file_path.stat().st_size
    init_url = f"{CNB_API_BASE}/{repo}/-/releases/{release_id}/asset-upload-url"
    _, resp = cnb_api_request(
        "POST",
        init_url,
        token,
        payload={
            "asset_name": file_path.name,
            "size": size,
            "overwrite": True,
            "ttl": 0,
        },
        expected_statuses=(200, 201),
    )
    if not resp or not resp.get("upload_url") or not resp.get("verify_url"):
        raise SystemExit(f"获取 {file_path.name} 预签名上传地址失败，响应: {resp}")

    upload_url = str(resp["upload_url"])
    verify_url = str(resp["verify_url"])
    if verify_url.startswith("/"):
        verify_url = f"{CNB_API_BASE}{verify_url}"

    print(f"上传附件: {file_path.name} ({size / (1024 * 1024):.2f} MiB)…")
    put_file_to_presigned_url(upload_url, file_path)
    cnb_api_request("POST", verify_url, token, expected_statuses=(200, 201, 204))
    print(f"  已确认上传: {file_path.name}")


def collect_assets(dist_dir: Path, manifest_path: Path | None) -> list[Path]:
    """收集所有待上传的发行产物与可选归档清单文件。"""
    files: list[Path] = []
    for pattern in ("*.exe", "*.zip", "*.tar.gz"):
        files.extend(sorted(dist_dir.glob(pattern)))
    if not files:
        raise SystemExit(f"目录 {dist_dir} 下未找到任何可上传的构建产物")
    if manifest_path is not None and manifest_path.is_file():
        files.append(manifest_path)
    return files


def main() -> None:
    parser = argparse.ArgumentParser(description="通过 CNB OpenAPI 发布 Release 与产物附件")
    parser.add_argument("--repo", required=True, help="CNB 仓库路径（如 0o00o0/Hare）")
    parser.add_argument("--tag", required=True, help="发布标签名（如 v0.1.8）")
    parser.add_argument("--title", required=True, help="Release 标题")
    parser.add_argument("--notes-file", type=Path, required=True, help="Release 说明 Markdown 文件")
    parser.add_argument("--dist-dir", type=Path, required=True, help="本地构建产物目录")
    parser.add_argument("--manifest", type=Path, default=None, help="可选一并上传的 CNB latest.json")
    parser.add_argument("--target-branch", default="main", help="CNB 锚点分支名（默认 main）")
    parser.add_argument(
        "--prerelease",
        required=True,
        choices=["true", "false"],
        help="是否为预发布版本",
    )
    args = parser.parse_args()

    token = os.environ.get("CNB_TOKEN", "").strip()
    if not token:
        raise SystemExit("缺少环境变量 CNB_TOKEN")

    body = args.notes_file.read_text(encoding="utf-8") if args.notes_file.is_file() else ""
    prerelease = args.prerelease == "true"

    release_id = ensure_release(
        repo=args.repo,
        tag=args.tag,
        target_branch=args.target_branch,
        title=args.title,
        body=body,
        prerelease=prerelease,
        token=token,
    )

    assets = collect_assets(args.dist_dir, args.manifest)
    for asset_path in assets:
        upload_release_asset(args.repo, release_id, asset_path, token)

    print(f"CNB Release {args.tag} 发布完成（共 {len(assets)} 个附件）")


if __name__ == "__main__":
    main()
