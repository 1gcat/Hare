"""将 utils/icon.svg 渲染并生成 Hare Windows 宿主所需的全部应用图标。

用法（推荐 uv 自动管理依赖）：
    uv run --with pillow --with resvg-py python utils/convert_svg_to_icon.py
"""

from __future__ import annotations

import io
import struct
import sys
from pathlib import Path

import resvg_py
from PIL import Image


def render_svg(svg_text: str, size: int, supersample: int = 4) -> Image.Image:
    """以超采样方式将 SVG 渲染为指定尺寸的 RGBA 图像，保证小尺寸抗锯齿锐利。"""
    png_bytes = resvg_py.svg_to_bytes(
        svg_string=svg_text,
        width=size * supersample,
        height=size * supersample,
    )
    img = Image.open(io.BytesIO(png_bytes)).convert("RGBA")
    return img.resize((size, size), Image.LANCZOS)


def reorder_ico_largest_first(ico_path: Path) -> None:
    """重排 ICO 目录项使 256px 帧排在首位，确保窗口与任务栏高 DPI 下不模糊。"""
    data = ico_path.read_bytes()
    count = struct.unpack("<H", data[4:6])[0]

    entries = []
    for i in range(count):
        offset = 6 + 16 * i
        width = data[offset] or 256
        height = data[offset + 1] or 256
        size = struct.unpack("<I", data[offset + 8 : offset + 12])[0]
        data_offset = struct.unpack("<I", data[offset + 12 : offset + 16])[0]
        entries.append(
            (width, height, data[offset : offset + 16], data[data_offset : data_offset + size])
        )

    entries.sort(key=lambda e: -e[0])

    header = data[:6]
    directory = b"".join(e[2] for e in entries)
    payload = b"".join(e[3] for e in entries)

    out = bytearray(header + directory)
    cursor = 6 + 16 * count
    for i, (_, _, _, blob) in enumerate(entries):
        offset = 6 + 16 * i
        out[offset + 8 : offset + 12] = struct.pack("<I", len(blob))
        out[offset + 12 : offset + 16] = struct.pack("<I", cursor)
        cursor += len(blob)
    out += payload
    ico_path.write_bytes(out)


def write_ico(base_image: Image.Image, output_path: Path) -> None:
    """生成含 256/128/64/48/32/24/16 多尺寸帧的标准 Windows .ico 文件。"""
    sizes = [(256, 256), (128, 128), (64, 64), (48, 48), (32, 32), (24, 24), (16, 16)]
    base_image.save(output_path, format="ICO", sizes=sizes)
    reorder_ico_largest_first(output_path)


def main() -> None:
    repo_root = Path(__file__).resolve().parent.parent
    svg_path = repo_root / "utils" / "icon.svg"
    icons_dir = repo_root / "app" / "icons"

    if not svg_path.is_file():
        print(f"错误: 找不到源文件 {svg_path}", file=sys.stderr)
        sys.exit(1)

    icons_dir.mkdir(parents=True, exist_ok=True)
    svg_text = svg_path.read_text(encoding="utf-8")

    # 高清源图（供文档/通用场景与 ICO 采样）
    img_512 = render_svg(svg_text, 512, supersample=2)
    img_512.save(icons_dir / "icon.png", dpi=(72, 72))
    print(f"已生成: {icons_dir / 'icon.png'}")

    # 托盘图标高清源（AppResourceService 注册为 tray_icon）
    img_256 = render_svg(svg_text, 256, supersample=4)
    img_256.save(icons_dir / "128x128@2x.png", dpi=(72, 72))
    print(f"已生成: {icons_dir / '128x128@2x.png'}")

    # Windows 主程序嵌入图标与安装包图标（16~256 多帧）
    ico_path = icons_dir / "icon.ico"
    write_ico(img_512, ico_path)
    print(f"已生成: {ico_path}")


if __name__ == "__main__":
    main()
