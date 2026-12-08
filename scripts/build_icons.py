#!/usr/bin/env python3
"""Regenerate the Windows executable icon for the Duckweed mark.

`docs-public/assets/duckweed-mark.svg` is the design source and
`docs-public/assets/duckweed-mark.png` is its 1024x1024 raster render. This
script turns the render into the multi-size icon that `crates/duckweed-cli/build.rs`
embeds into `duckweed.exe`:

    crates/duckweed-cli/assets/duckweed.ico

The generated file is committed so every build (including CI, which does not
have these tools) picks up the same bytes. Re-run this script only when the mark
changes. It needs macOS for `sips` (the size rendering); the ICO itself is
assembled directly as 32-bit BGRA entries so both the MSVC resource compiler and
`windres` can read it.
"""

from __future__ import annotations

import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / "docs-public" / "assets" / "duckweed-mark.png"
DESTINATION = ROOT / "crates" / "duckweed-cli" / "assets" / "duckweed.ico"

# Explorer picks a nearby size for the taskbar, list views and the huge-icon
# view; 256 is the largest size Windows 10/11 renders for an icon.
ICO_SIZES = (16, 24, 32, 48, 64, 128, 256)


def render(size: int, destination: Path) -> None:
    subprocess.run(
        ["sips", "-z", str(size), str(size), str(SOURCE), "--out", str(destination)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def read_png_rgba(path: Path) -> tuple[int, int, bytes]:
    """Decode an 8-bit RGBA or RGB PNG into top-down RGBA bytes."""
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise SystemExit(f"{path}: not a PNG file")

    width = height = bit_depth = color_type = None
    compressed = bytearray()
    offset = 8
    while offset < len(data):
        length = struct.unpack(">I", data[offset : offset + 4])[0]
        kind = data[offset + 4 : offset + 8]
        payload = data[offset + 8 : offset + 8 + length]
        offset += 12 + length
        if kind == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(
                ">IIBBBBB", payload
            )
        elif kind == b"IDAT":
            compressed += payload
        elif kind == b"IEND":
            break

    if width is None or height is None:
        raise SystemExit(f"{path}: missing IHDR chunk")
    if bit_depth != 8 or color_type not in (2, 6):
        raise SystemExit(
            f"{path}: expected 8-bit RGB/RGBA, got depth {bit_depth} type {color_type}"
        )
    if interlace:
        raise SystemExit(f"{path}: interlaced PNGs are not supported")

    samples = 4 if color_type == 6 else 3
    stride = width * samples
    raw = zlib.decompress(bytes(compressed))
    pixels = bytearray(height * stride)
    previous = bytearray(stride)
    position = 0
    for row in range(height):
        filter_kind = raw[position]
        position += 1
        line = bytearray(raw[position : position + stride])
        position += stride
        if filter_kind == 1:
            for index in range(samples, stride):
                line[index] = (line[index] + line[index - samples]) & 0xFF
        elif filter_kind == 2:
            for index in range(stride):
                line[index] = (line[index] + previous[index]) & 0xFF
        elif filter_kind == 3:
            for index in range(stride):
                left = line[index - samples] if index >= samples else 0
                line[index] = (line[index] + ((left + previous[index]) >> 1)) & 0xFF
        elif filter_kind == 4:
            for index in range(stride):
                if index >= samples:
                    left = line[index - samples]
                    upper_left = previous[index - samples]
                else:
                    left = upper_left = 0
                upper = previous[index]
                estimate = left + upper - upper_left
                pa = abs(estimate - left)
                pb = abs(estimate - upper)
                pc = abs(estimate - upper_left)
                if pa <= pb and pa <= pc:
                    predictor = left
                elif pb <= pc:
                    predictor = upper
                else:
                    predictor = upper_left
                line[index] = (line[index] + predictor) & 0xFF
        elif filter_kind != 0:
            raise SystemExit(f"{path}: unknown row filter {filter_kind}")
        pixels[row * stride : (row + 1) * stride] = line
        previous = line

    if samples == 3:
        expanded = bytearray(width * height * 4)
        for index in range(width * height):
            expanded[index * 4 : index * 4 + 3] = pixels[index * 3 : index * 3 + 3]
            expanded[index * 4 + 3] = 0xFF
        pixels = expanded
    return width, height, bytes(pixels)


def dib_entry(width: int, height: int, rgba: bytes) -> bytes:
    """One ICO image entry: 32-bit bottom-up BGRA plus a zeroed AND mask."""
    xor = bytearray(width * height * 4)
    for y in range(height):
        source = (height - 1 - y) * width * 4
        target = y * width * 4
        for x in range(width):
            r, g, b, a = rgba[source + x * 4 : source + x * 4 + 4]
            xor[target + x * 4 : target + x * 4 + 4] = bytes((b, g, r, a))
    mask_stride = (width + 31) // 32 * 4
    mask = bytes(mask_stride * height)
    header = struct.pack(
        "<IiiHHIIiiII",
        40,  # biSize
        width,
        height * 2,  # XOR bitmap + AND mask
        1,  # biPlanes
        32,  # biBitCount
        0,  # BI_RGB
        len(xor) + len(mask),
        0,
        0,
        0,
        0,
    )
    return header + bytes(xor) + mask


def main() -> None:
    if not SOURCE.is_file():
        raise SystemExit(f"missing source image: {SOURCE}")
    if shutil.which("sips") is None:
        raise SystemExit(
            "missing sips (run this script on macOS; the generated icon is committed)"
        )

    with tempfile.TemporaryDirectory(prefix="duckweed-icon-") as directory:
        work_dir = Path(directory)
        rendered: dict[int, Path] = {}
        for size in ICO_SIZES:
            rendered[size] = work_dir / f"{size}.png"
            render(size, rendered[size])

        entries = []
        for size in ICO_SIZES:
            width, height, rgba = read_png_rgba(rendered[size])
            if width != size or height != size:
                raise SystemExit(
                    f"{rendered[size]}: expected {size}x{size}, got {width}x{height}"
                )
            entries.append((size, dib_entry(width, height, rgba)))

    header = struct.pack("<HHH", 0, 1, len(entries))
    directory = bytearray()
    blobs = bytearray()
    data_offset = len(header) + 16 * len(entries)
    for size, blob in entries:
        # 256 is stored as 0 in the directory's one-byte dimension fields.
        directory += struct.pack(
            "<BBBBHHII",
            0 if size >= 256 else size,
            0 if size >= 256 else size,
            0,
            0,
            1,
            32,
            len(blob),
            data_offset,
        )
        blobs += blob
        data_offset += len(blob)
    DESTINATION.write_bytes(header + bytes(directory) + bytes(blobs))
    print(f"{DESTINATION.relative_to(ROOT)}: {DESTINATION.stat().st_size} bytes")


if __name__ == "__main__":
    sys.exit(main())
