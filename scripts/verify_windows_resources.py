#!/usr/bin/env python3
"""Verify the release executable's Windows icon group and version resource.

Run this on Windows after a release build. The icon group and its `RT_ICON`
payloads are read through the native resource loader, and the version fields
through the native version API, so the PE and the `VERSIONINFO` tree are not
parsed here. Unrelated resources, including named ones, are never inspected.
The expected version comes from `cargo metadata`, not from parsing `Cargo.toml`.
"""

from __future__ import annotations

import ctypes
import json
import re
import struct
import subprocess
import sys
from ctypes import wintypes
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ICON = ROOT / "crates" / "duckweed-cli" / "assets" / "duckweed.ico"
SIZES = (16, 24, 32, 48, 64, 128, 256)

RT_ICON = 3
RT_GROUP_ICON = 14
# `build.rs` writes the icon group with resource ID 1 and the 0409/1200 string
# table. Both are part of the build contract asserted below.
ICON_GROUP_ID = 1
VERSION_TABLE = r"\StringFileInfo\040904b0"
LOAD_AS_RESOURCE = 0x00000002 | 0x00000020  # DATAFILE | IMAGE_RESOURCE


def fail(message: str) -> None:
    raise SystemExit(f"verify_windows_resources: {message}")


def check(condition: object, message: str) -> None:
    if not condition:
        fail(message)


def read_ico() -> dict[int, bytes]:
    """Read the checked-in ICO and return its 32-bit images keyed by width."""
    data = ICON.read_bytes()
    check(len(data) >= 6, f"{ICON} is too short to be an ICO file")
    check(data[:4] == b"\0\0\1\0", f"{ICON} is not a valid ICO file")
    count = struct.unpack_from("<H", data, 4)[0]
    check(count == len(SIZES), f"{ICON} has {count} images, expected {len(SIZES)}")
    check(
        6 + count * 16 <= len(data),
        f"{ICON} has a truncated icon directory",
    )

    images: dict[int, bytes] = {}
    for index in range(count):
        width, height, _, _, planes, bits, size, offset = struct.unpack_from(
            "<BBBBHHII", data, 6 + index * 16
        )
        width, height = width or 256, height or 256
        check(
            width == height and planes == 1 and bits == 32,
            f"{ICON} entry {index} is not a 32-bit square",
        )
        check(
            offset + size <= len(data),
            f"{ICON} entry {index} points past the end of the file",
        )
        check(width not in images, f"{ICON} repeats the {width}px image")
        images[width] = data[offset : offset + size]
    check(set(images) == set(SIZES), f"{ICON} does not have the expected sizes")
    return images


def cargo_version() -> str:
    """Return the duckweed-cli package version from Cargo's own metadata."""
    try:
        completed = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--locked", "--format-version", "1"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=True,
        )
    except subprocess.CalledProcessError as error:
        fail(f"cargo metadata failed: {error.stderr.strip()}")
    try:
        metadata = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        fail(f"cargo metadata returned invalid JSON: {error}")
    package = next(
        (p for p in metadata.get("packages", []) if p.get("name") == "duckweed-cli"),
        None,
    )
    check(package is not None, "cargo metadata has no duckweed-cli package")
    return str(package["version"])


def version_numbers(version: str) -> tuple[int, int, int, int]:
    match = re.match(r"^(\d+)\.(\d+)\.(\d+)", version)
    check(match is not None, f"package version {version!r} is not x.y.z")
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)), 0)


def load_kernel32():
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.LoadLibraryExW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.HANDLE,
        wintypes.DWORD,
    ]
    kernel32.LoadLibraryExW.restype = wintypes.HMODULE
    kernel32.FreeLibrary.argtypes = [wintypes.HMODULE]
    kernel32.FreeLibrary.restype = wintypes.BOOL
    kernel32.FindResourceW.argtypes = [
        wintypes.HMODULE,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    kernel32.FindResourceW.restype = wintypes.HANDLE
    kernel32.SizeofResource.argtypes = [wintypes.HMODULE, wintypes.HANDLE]
    kernel32.SizeofResource.restype = wintypes.DWORD
    kernel32.LoadResource.argtypes = [wintypes.HMODULE, wintypes.HANDLE]
    kernel32.LoadResource.restype = ctypes.c_void_p
    kernel32.LockResource.argtypes = [ctypes.c_void_p]
    kernel32.LockResource.restype = ctypes.c_void_p
    return kernel32


def resource(kernel32, module, kind: int, name: int) -> bytes:
    info = kernel32.FindResourceW(
        module, ctypes.c_void_p(name), ctypes.c_void_p(kind)
    )
    check(info, f"resource type {kind} id {name} is missing")
    size = kernel32.SizeofResource(module, info)
    data = kernel32.LoadResource(module, info)
    pointer = kernel32.LockResource(data)
    check(size and data and pointer, f"resource type {kind} id {name} cannot be read")
    return ctypes.string_at(pointer, size)


def load_version(path: Path):
    version = ctypes.WinDLL("version", use_last_error=True)
    version.GetFileVersionInfoSizeW.argtypes = [
        wintypes.LPCWSTR,
        ctypes.POINTER(wintypes.DWORD),
    ]
    version.GetFileVersionInfoSizeW.restype = wintypes.DWORD
    version.GetFileVersionInfoW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
    ]
    version.GetFileVersionInfoW.restype = wintypes.BOOL
    version.VerQueryValueW.argtypes = [
        ctypes.c_void_p,
        wintypes.LPCWSTR,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(wintypes.UINT),
    ]
    version.VerQueryValueW.restype = wintypes.BOOL

    handle = wintypes.DWORD()
    size = version.GetFileVersionInfoSizeW(str(path), ctypes.byref(handle))
    check(size, f"{path} has no VERSIONINFO resource")
    buffer = ctypes.create_string_buffer(size)
    check(
        version.GetFileVersionInfoW(
            str(path), 0, size, ctypes.cast(buffer, ctypes.c_void_p)
        ),
        f"cannot read the VERSIONINFO resource from {path}",
    )
    return version, buffer


def query(version, buffer, block: str) -> tuple[int, int]:
    pointer = ctypes.c_void_p()
    length = wintypes.UINT()
    check(
        version.VerQueryValueW(
            ctypes.cast(buffer, ctypes.c_void_p),
            block,
            ctypes.byref(pointer),
            ctypes.byref(length),
        )
        and pointer.value,
        f"VERSIONINFO is missing {block!r}",
    )
    return pointer.value, length.value


def check_version(path: Path, cargo_version: str, numbers: tuple[int, int, int, int]) -> None:
    version, buffer = load_version(path)
    pointer, length = query(version, buffer, "\\")
    check(length >= 52, "VERSIONINFO has a truncated VS_FIXEDFILEINFO")
    fixed = struct.unpack_from("<13I", ctypes.string_at(pointer, 52))
    check(fixed[0] == 0xFEEF04BD, "VERSIONINFO has a bad VS_FIXEDFILEINFO signature")
    for label, high, low in (("FileVersion", 2, 3), ("ProductVersion", 4, 5)):
        actual = (
            fixed[high] >> 16,
            fixed[high] & 0xFFFF,
            fixed[low] >> 16,
            fixed[low] & 0xFFFF,
        )
        check(actual == numbers, f"numeric {label} is {actual}, expected {numbers}")
        pointer, _ = query(version, buffer, f"{VERSION_TABLE}\\{label}")
        value = ctypes.wstring_at(pointer)
        check(value == cargo_version, f"{label} is {value!r}, expected {cargo_version!r}")


def check_icons(kernel32, module, expected: dict[int, bytes]) -> None:
    group = resource(kernel32, module, RT_GROUP_ICON, ICON_GROUP_ID)
    check(len(group) >= 6, "icon group is truncated")
    reserved, kind, count = struct.unpack_from("<HHH", group)
    check(
        reserved == 0 and kind == 1 and count == len(SIZES),
        "icon group header is invalid",
    )
    check(6 + count * 14 <= len(group), "icon group is truncated")

    seen: dict[int, int] = {}
    for index in range(count):
        width, height, _, _, planes, bits, size, icon_id = struct.unpack_from(
            "<BBBBHHIH", group, 6 + index * 14
        )
        width, height = width or 256, height or 256
        check(
            width in expected and width not in seen and height == width,
            f"icon group entry {index} has an unexpected size",
        )
        check(
            planes == 1 and bits == 32,
            f"{width}px icon group entry is not a 32-bit icon",
        )
        check(
            size == len(expected[width]),
            f"{width}px icon payload length differs from the ICO source",
        )
        payload = resource(kernel32, module, RT_ICON, icon_id)
        check(payload == expected[width], f"{width}px icon payload differs from the ICO source")
        seen[width] = icon_id

    check(set(seen) == set(SIZES), f"icon group sizes are {sorted(seen)}, expected {list(SIZES)}")


def main() -> None:
    if len(sys.argv) != 2:
        fail("usage: python scripts/verify_windows_resources.py <duckweed.exe>")
    if sys.platform != "win32":
        fail("this check uses Windows resource APIs; run it on Windows")

    executable = Path(sys.argv[1]).resolve()
    check(executable.is_file(), f"missing executable: {executable}")

    expected = read_ico()
    version = cargo_version()
    numbers = version_numbers(version)

    kernel32 = load_kernel32()
    module = kernel32.LoadLibraryExW(str(executable), None, LOAD_AS_RESOURCE)
    check(module, f"cannot load {executable} as a resource module")
    try:
        check_icons(kernel32, module, expected)
    finally:
        kernel32.FreeLibrary(module)
    check_version(executable, version, numbers)

    sizes = ", ".join(str(size) for size in SIZES)
    print(
        f"{executable}: icon group {ICON_GROUP_ID} has {len(SIZES)} icons "
        f"({sizes}); VERSIONINFO matches Cargo version {version}"
    )


if __name__ == "__main__":
    main()
