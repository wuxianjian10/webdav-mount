#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""把 WinAppSDK 自包含运行时打包成内嵌资源。

用法（必须在 `cargo build --release` 之后跑，因为要读它产出的运行时目录）::

    python tools/pack_runtime.py

产物::

    assets/runtime_bundle.bin   魔数 + deflate 压缩的文件表
    assets/runtime_bundle.txt   第一行 present，第二行内容哈希（十六进制）

然后再 `cargo build --release`，build.rs 会把这两个文件内嵌进 exe。

## 包格式（与 src/runtime.rs 的 extract() 一一对应）

::

    magic   : b"WDMRTB01"                      （8 字节）
    payload : raw deflate 压缩的下列内容
        u32  file_count            （小端）
        重复 file_count 次：
            u16  path_len          （UTF-8 字节数）
            path                   （'/' 分隔的相对路径）
            u32  data_len          （小端）
            data

注意是 **raw deflate**（`wbits=-15`），不是 zlib 流——Rust 侧用的是
`flate2::read::DeflateDecoder`，它只认 raw deflate。

## 哈希

FNV-1a 64，对最终的 `runtime_bundle.bin`（含魔数）计算。
只用来判断「已解压的那套运行时是不是这一份」，不做安全用途。
"""

import os
import struct
import sys
import zlib

MAGIC = b"WDMRTB01"
BUNDLE_DIR_NAME = "naui-winappsdk"
MANIFEST_NAME = "naui-winappsdk.manifest"


def force_utf8_stdio() -> None:
    """把 stdout/stderr 强制成 UTF-8。

    Windows 上 Python 默认按 locale 编码输出（GitHub Actions 的 windows-latest
    是 cp1252），本脚本打印的中文会直接抛
    ``UnicodeEncodeError: 'charmap' codec can't encode characters``，
    明明打包成功却以退出码 1 失败。errors="replace" 保证任何情况下都不崩。
    """
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            # 不是 TextIOWrapper（例如被重定向成自定义对象）就放弃，交给调用方
            pass


def fnv1a64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for byte in data:
        h ^= byte
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def collect_files(root: str):
    """递归收集 (相对路径, 数据)，相对路径用 '/' 分隔。"""
    out = []
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, root).replace(os.sep, "/")
            with open(full, "rb") as f:
                out.append((rel, f.read()))
    out.sort(key=lambda item: item[0])
    return out


def main() -> int:
    force_utf8_stdio()
    here = os.path.dirname(os.path.abspath(__file__))
    app_dir = os.path.dirname(here)
    bundle_dir = os.path.join(app_dir, "target", "release", BUNDLE_DIR_NAME)

    if not os.path.isdir(bundle_dir):
        print(f"找不到运行时目录：{bundle_dir}", file=sys.stderr)
        print("先运行 cargo build --release", file=sys.stderr)
        return 1

    manifest = os.path.join(bundle_dir, MANIFEST_NAME)
    if not os.path.isfile(manifest):
        print(f"运行时目录里没有 {MANIFEST_NAME}：{bundle_dir}", file=sys.stderr)
        return 1

    files = collect_files(bundle_dir)
    if not files:
        print("运行时目录是空的", file=sys.stderr)
        return 1

    payload = bytearray()
    payload += struct.pack("<I", len(files))
    total_raw = 0
    for rel, data in files:
        rel_bytes = rel.encode("utf-8")
        if len(rel_bytes) > 0xFFFF:
            print(f"路径过长：{rel}", file=sys.stderr)
            return 1
        payload += struct.pack("<H", len(rel_bytes))
        payload += rel_bytes
        payload += struct.pack("<I", len(data))
        payload += data
        total_raw += len(data)

    # raw deflate：wbits=-15
    compressor = zlib.compressobj(level=9, method=zlib.DEFLATED, wbits=-15)
    compressed = compressor.compress(bytes(payload)) + compressor.flush()

    blob = MAGIC + compressed
    digest = fnv1a64(blob)

    assets = os.path.join(app_dir, "assets")
    os.makedirs(assets, exist_ok=True)
    bin_path = os.path.join(assets, "runtime_bundle.bin")
    info_path = os.path.join(assets, "runtime_bundle.txt")

    with open(bin_path, "wb") as f:
        f.write(blob)
    with open(info_path, "w", encoding="utf-8", newline="\n") as f:
        f.write(f"present\n{digest:016x}\n")

    print(f"文件数      : {len(files)}")
    print(f"原始大小    : {total_raw / 1048576:.1f} MB")
    print(f"压缩后大小  : {len(blob) / 1048576:.1f} MB")
    print(f"哈希        : {digest:016x}")
    print(f"已写出      : {bin_path}")
    print()
    print("现在重新运行 cargo build --release，把运行时内嵌进 exe。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
