#!/usr/bin/env python3
"""生成 LaterTerm 图标资源。"""
from __future__ import annotations

import argparse
import io
import sys
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SOURCE = ROOT / "assets" / "logo.png"
PNG_SIZES = (16, 24, 32, 48, 64, 128, 256, 512, 1024)
ICO_SIZES = (16, 24, 32, 48, 64, 128, 256)
# 只用现代 PNG 类型槽（ic07-ic14；ic11-ic14 是 Retina 2x 视图，16/32px
# 由系统高质量缩放）。legacy 的 icp4/icp5/icp6 不再写入——iconutil 对其中
# 的 PNG payload 会解码成噪声（真机 Finder 走 LaunchServices 不受影响，
# 但统一口径免歧义），macOS 10.13+ 对纯 PNG 槽 icns 全支持。
ICNS_SLOTS = (
    (b"ic07", 128), (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024),
    (b"ic11", 32), (b"ic12", 64), (b"ic13", 256), (b"ic14", 512),
)
# Apple 官方图标模板（Big Sur+）：1024 画布、主体 824×824 居中（约 80.5%），
# 四周透明留白——访达/Dock 里与邻居图标视觉重量一致。源图自带的少量边距先
# 按 alpha 边界裁掉再统一缩放，主体精确落位；全出血方块在小尺寸档会显得
# 又大又憋（v0.1.5 真机反馈：访达最小档图标「怪」）。
ICNS_CANVAS = 1024
ICNS_CONTENT = 824


def icns_master(image: Image.Image) -> Image.Image:
    """macOS icns 专用母版：源图按 alpha 边界裁齐后等比缩到 824，居中贴进
    1024 透明画布。"""
    alpha_bbox = image.getchannel("A").getbbox()
    trimmed = image.crop(alpha_bbox) if alpha_bbox else image
    scale = ICNS_CONTENT / max(trimmed.size)
    art = trimmed.resize(
        (round(trimmed.width * scale), round(trimmed.height * scale)),
        Image.Resampling.LANCZOS,
    )
    canvas = Image.new("RGBA", (ICNS_CANVAS, ICNS_CANVAS), (0, 0, 0, 0))
    canvas.paste(
        art,
        ((ICNS_CANVAS - art.width) // 2, (ICNS_CANVAS - art.height) // 2),
        art,
    )
    return canvas


def png_bytes(image: Image.Image, size: int) -> bytes:
    resized = image.resize((size, size), Image.Resampling.LANCZOS)
    out = io.BytesIO()
    resized.save(out, format="PNG", optimize=False, compress_level=9)
    return out.getvalue()


def container_bytes(image: Image.Image, fmt: str, sizes: tuple[int, ...]) -> bytes:
    if fmt == "ICO":
        out = io.BytesIO()
        image.save(out, format="ICO", sizes=[(s, s) for s in sizes], optimize=False)
        return out.getvalue()
    # ICNS 标准 PNG slots；ic11-ic14 是对应的 Retina 2x 视图。
    blocks = []
    for kind, size in ICNS_SLOTS:
        payload = png_bytes(image, size)
        blocks.append(kind + (len(payload) + 8).to_bytes(4, "big") + payload)
    body = b"".join(blocks)
    return b"icns" + (len(body) + 8).to_bytes(4, "big") + body


def decode_image(data: bytes) -> Image.Image:
    image = Image.open(io.BytesIO(data))
    image.load()
    return image


def pixels_match(expected: bytes, actual: bytes) -> bool:
    left, right = decode_image(expected), decode_image(actual)
    return left.size == right.size and left.mode == right.mode and left.tobytes() == right.tobytes()


def icns_chunks(data: bytes) -> dict[bytes, bytes]:
    if len(data) < 8 or data[:4] != b"icns" or int.from_bytes(data[4:8], "big") != len(data):
        raise ValueError("icns header mismatch")
    chunks: dict[bytes, bytes] = {}
    offset = 8
    while offset < len(data):
        kind = data[offset:offset + 4]
        length = int.from_bytes(data[offset + 4:offset + 8], "big")
        if length < 8 or offset + length > len(data):
            raise ValueError("icns chunk overflow")
        chunks[kind] = data[offset + 8:offset + length]
        offset += length
    return chunks


def content_matches(path: Path, expected: bytes) -> bool:
    """字节不一致时降级为内容（像素）比较：PNG 编码字节随 zlib/平台变化属
    正常态（macOS 生成、Linux CI 校验的布局），像素一致即视为同步；解析
    失败一律按漂移处理。"""
    try:
        actual = path.read_bytes()
        if path.suffix == ".png":
            return pixels_match(expected, actual)
        if path.suffix == ".icns":
            expected_chunks = icns_chunks(expected)
            actual_chunks = icns_chunks(actual)
            return set(expected_chunks) == set(actual_chunks) and all(
                pixels_match(expected_chunks[kind], actual_chunks[kind])
                for kind in expected_chunks
            )
        if path.suffix == ".ico":
            expected_ico = decode_image(expected)
            actual_ico = decode_image(actual)
            if sorted(expected_ico.ico.sizes()) != sorted(actual_ico.ico.sizes()):
                return False
            for size in expected_ico.ico.sizes():
                expected_ico.size = size
                actual_ico.size = size
                if expected_ico.tobytes() != actual_ico.tobytes():
                    return False
            return True
        return False
    except Exception:
        return False


def expected_outputs(source: Path, output_dir: Path) -> dict[Path, bytes]:
    with Image.open(source) as image:
        if image.format != "PNG" or image.size != (500, 500) or image.mode != "RGBA":
            raise ValueError("source must be a 500x500 RGBA PNG")
        image.load()
        outputs = {
            output_dir / "png" / f"laterterm-{s}.png": png_bytes(image, s)
            for s in PNG_SIZES
        }
        outputs[output_dir / "laterterm.ico"] = container_bytes(image, "ICO", ICO_SIZES)
        outputs[output_dir / "laterterm.icns"] = container_bytes(icns_master(image), "ICNS", ())
        return outputs


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 LaterTerm PNG、ICO、ICNS 图标")
    parser.add_argument("--source", type=Path, default=DEFAULT_SOURCE)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "assets" / "icons")
    parser.add_argument("--check", action="store_true", help="只检查输出是否与当前源图一致")
    args = parser.parse_args()
    source = args.source.resolve()
    output_dir = args.output_dir.absolute()
    if output_dir.exists() and output_dir.is_symlink():
        parser.error(f"output directory must not be a symlink: {output_dir}")
    if not source.is_file():
        parser.error(f"source not found: {source}")
    try:
        outputs = expected_outputs(source, output_dir)
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    drift = []
    if args.check:
        for path, data in outputs.items():
            if not path.is_file() or (path.read_bytes() != data and not content_matches(path, data)):
                drift.append(path)
        if drift:
            print("drift detected:")
            print("\n".join(str(path) for path in drift))
            return 1
        print("icons are up to date")
        return 0
    for path, data in outputs.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.is_file() and path.read_bytes() == data:
            continue
        path.write_bytes(data)
        print(f"wrote {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
