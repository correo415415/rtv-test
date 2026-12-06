#!/usr/bin/env python3
"""Bundles the TRANSITIVE library closure of a binary on Termux.

Runs INSIDE the Termux userland (termux-docker container or a real
device). Walks the NEEDED entries (readelf -d) of the binary and,
recursively, of every resolved library; copies to an output directory
everything that lives in the given search dirs (e.g. our own FFmpeg and
$PREFIX/lib — things installed with pkg that may NOT be on the user's
phone, like libdav1d). Anything not found in any search dir must be an
Android system library (bionic: libc/libm/libdl/liblog...), present on
every device; if it isn't on that allowlist, it's an error.

Why: the termux package used to carry only the FFmpeg libs, but that
FFmpeg links Termux's libdav1d -> on a phone without
`pkg install libdav1d` the linker failed with "library ... not found".

Usage:
    python3 termux_bundle_libs.py <binary> <outdir> <searchdir>...
"""
import os
import re
import shutil
import subprocess
import sys

# Android SYSTEM libraries (bionic), guaranteed on every device. Any
# unresolved NEEDED that doesn't match here is a packaging bug.
BIONIC_OK = re.compile(
    r"^(libc|libm|libdl|liblog|libz|libstdc\+\+|ld-android|libdl_android)\.so$"
)


def needed(path: str) -> list[str]:
    out = subprocess.run(
        ["readelf", "-d", path], capture_output=True, text=True, check=True
    ).stdout
    return re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", out)


def main() -> int:
    if len(sys.argv) < 4:
        print(__doc__)
        return 2
    binary, outdir, searchdirs = sys.argv[1], sys.argv[2], sys.argv[3:]
    os.makedirs(outdir, exist_ok=True)

    bundled: dict[str, str] = {}
    system: list[str] = []
    queue = [binary]
    seen_files = set()

    while queue:
        f = queue.pop()
        real = os.path.realpath(f)
        if real in seen_files:
            continue
        seen_files.add(real)
        for name in needed(f):
            if name in bundled or name in system:
                continue
            for d in searchdirs:
                cand = os.path.join(d, name)
                if os.path.exists(cand):
                    src = os.path.realpath(cand)
                    # Copy the real CONTENT under the soname (the
                    # .so.61 -> .so.61.x.x symlinks don't survive docker
                    # cp/tar reliably).
                    shutil.copy2(src, os.path.join(outdir, name))
                    bundled[name] = src
                    queue.append(src)
                    break
            else:
                if BIONIC_OK.match(name):
                    system.append(name)
                else:
                    print(f"ERROR: '{name}' is neither in the search dirs "
                          f"nor a known bionic lib", file=sys.stderr)
                    return 1

    print(f"bundled ({len(bundled)}):")
    for n, src in sorted(bundled.items()):
        print(f"  {n:28} <- {src}")
    print(f"from the Android system ({len(system)}): {', '.join(sorted(system))}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
