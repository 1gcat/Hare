#!/usr/bin/env python3
"""生成 Hare 静态更新清单 `latest.json`（GitHub Releases 与 CNB 镜像共用单一脚本）。"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
from pathlib import Path


def expected_artifacts(version: str) -> dict[str, str]:
    """返回指定版本必须齐备的全部发行产物映射（资产键 -> 精确文件名）。"""
    return {
        "windows-x64-installer": f"Hare-{version}-windows-x64-setup.exe",
        "windows-arm64-installer": f"Hare-{version}-windows-arm64-setup.exe",
        "windows-x64-portable": f"Hare-{version}-windows-x64-portable.zip",
        "windows-arm64-portable": f"Hare-{version}-windows-arm64-portable.zip",
        "linux-x64-standard": f"Hare-{version}-linux-x64.tar.gz",
        "linux-x64-portable": f"Hare-{version}-linux-x64-portable.tar.gz",
        "linux-arm64-standard": f"Hare-{version}-linux-arm64.tar.gz",
        "linux-arm64-portable": f"Hare-{version}-linux-arm64-portable.tar.gz",
    }


def sha256_file(path: Path) -> str:
    """分块计算文件的小写 SHA-256 十六进制摘要。"""
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_manifest(
    dist_dir: Path,
    version: str,
    tag: str,
    prerelease: bool,
    release_base_url: str,
    notes_path: Path | None,
) -> dict:
    """校验构建产物完整并组装 schema_version=1 的静态更新清单字典。"""
    base = release_base_url.rstrip("/")
    assets: dict[str, dict[str, object]] = {}

    for key, filename in expected_artifacts(version).items():
        path = dist_dir / filename
        if not path.is_file():
            raise SystemExit(f"缺少用于生成 latest.json 的预期产物: {path}")
        assets[key] = {
            "name": filename,
            "url": f"{base}/download/{tag}/{filename}",
            "size": path.stat().st_size,
            "sha256": sha256_file(path),
        }

    notes = (
        notes_path.read_text(encoding="utf-8")
        if notes_path is not None and notes_path.is_file()
        else ""
    )
    published_at = (
        datetime.datetime.now(datetime.timezone.utc)
        .replace(microsecond=0)
        .isoformat()
        .replace("+00:00", "Z")
    )

    return {
        "schema_version": 1,
        "version": version,
        "tag_name": tag,
        "prerelease": prerelease,
        "published_at": published_at,
        "release_url": f"{base}/tag/{tag}",
        "notes": notes,
        "assets": assets,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="生成 Hare latest.json 更新清单")
    parser.add_argument("--dist-dir", type=Path, required=True, help="构建产物所在目录")
    parser.add_argument("--version", required=True, help="语义版本号（不含 v 前缀）")
    parser.add_argument("--tag", required=True, help="发布标签名（含 v 前缀）")
    parser.add_argument(
        "--prerelease",
        required=True,
        choices=["true", "false"],
        help="是否为预发布版本",
    )
    parser.add_argument(
        "--release-base-url",
        required=True,
        help="发布根 URL（如 https://github.com/1gcat/Hare/releases 或 https://cnb.cool/0o00o0/Hare/-/releases）",
    )
    parser.add_argument(
        "--notes-file",
        type=Path,
        default=None,
        help="可选发布说明文件路径（默认取 <dist-dir>/release_notes.txt）",
    )
    parser.add_argument("--output", type=Path, required=True, help="输出 latest.json 路径")
    args = parser.parse_args()

    notes_path = args.notes_file or (args.dist_dir / "release_notes.txt")
    manifest = build_manifest(
        dist_dir=args.dist_dir,
        version=args.version,
        tag=args.tag,
        prerelease=args.prerelease == "true",
        release_base_url=args.release_base_url,
        notes_path=notes_path,
    )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"已生成更新清单: {args.output} ({len(manifest['assets'])} 个产物)")


if __name__ == "__main__":
    main()
