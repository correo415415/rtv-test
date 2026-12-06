#!/usr/bin/env python3
"""Integration test: colorimetry (color.rs) through the `s` screenshot.

Solid-color fixtures with different tags; the center pixel of rtv's
PNG must match ffmpeg's own conversion (vf_scale honours the frame's
matrix/range):
  1. BT.709 tagged, 1280x720 (old rtv: BT.601 math → visibly off),
  2. untagged SD 640x360 (BT.601 guess),
  3. full-range (JPEG) BT.709,
  4. HDR10 (PQ, BT.2020): a grey at the 203-nit reference-white code
     must be tone-mapped to ≈231, not shown raw (≈148),
  5. interlaced content: the screenshot shows no combing.

Usage: python3 tests/integration_color.py [binary_path]
"""

import fcntl
import os
import pty
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
import zlib

RTV = os.environ.get("RTV_BIN") or os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rtv"
)
if len(sys.argv) > 1:
    RTV = sys.argv[1]
FAILS = []


def check(name, ok, detail=""):
    print(f"[color] {'OK' if ok else 'FAIL'}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


def ff(*args):
    subprocess.run(["ffmpeg", "-y", "-v", "error", *args], check=True)


def read_png(path):
    """Minimal PNG reader for rtv's own output (RGB8, filter 0)."""
    data = open(path, "rb").read()
    pos, idat = 8, b""
    w = h = 0
    while pos < len(data):
        n = struct.unpack(">I", data[pos:pos + 4])[0]
        kind = data[pos + 4:pos + 8]
        body = data[pos + 8:pos + 8 + n]
        if kind == b"IHDR":
            w, h = struct.unpack(">II", body[:8])
        elif kind == b"IDAT":
            idat += body
        pos += 12 + n
    raw = zlib.decompress(idat)
    row = w * 3
    pix = bytearray()
    for y in range(h):
        line = raw[y * (row + 1):(y + 1) * (row + 1)]
        assert line[0] == 0
        pix += line[1:]
    return w, h, bytes(pix)


def snapshot(fixture, tmp, tag):
    shots = os.path.join(tmp, "shots-" + tag)
    os.makedirs(shots)
    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", RTV_CONFIG="none", RTV_SCREENSHOT_DIR=shots)
    p = subprocess.Popen([RTV, fixture, "--no-audio", "--backend", "ascii"],
                         stdin=s, stdout=s, stderr=subprocess.DEVNULL, env=env, close_fds=True)
    os.close(s)

    def drain(d):
        end = time.time() + d
        while time.time() < end:
            if select.select([m], [], [], 0.1)[0]:
                try:
                    os.read(m, 65536)
                except OSError:
                    time.sleep(0.05)

    drain(1.5)
    os.write(m, b" ")
    drain(0.3)
    os.write(m, b"s")
    for _ in range(50):
        drain(0.1)
        if [f for f in os.listdir(shots) if f.endswith(".png")]:
            break
    drain(0.3)
    os.write(m, b"q")
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()
    pngs = [f for f in os.listdir(shots) if f.endswith(".png")]
    return read_png(os.path.join(shots, pngs[0])) if pngs else None


def ref_pixel(fixture, w, h):
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", fixture, "-frames:v", "1",
                          "-vf", "scale=out_range=full", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
                         check=True, capture_output=True).stdout
    i = ((h // 2) * w + w // 2) * 3
    return tuple(raw[i:i + 3])


def center(img):
    w, h, pix = img
    i = ((h // 2) * w + w // 2) * 3
    return tuple(pix[i:i + 3])


def close(a, b, tol):
    return all(abs(x - y) <= tol for x, y in zip(a, b))


def main():
    if not shutil.which("ffmpeg") or not os.path.isfile(RTV):
        print("[color] SKIP: ffmpeg or binary missing")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-color-")
    col = "color=c=0x20C040:size={}:rate=10:duration=3"
    try:
        # 1-3: SDR matrices / ranges.
        cases = [
            ("bt709", "1280x720", ["-vf", "scale=out_color_matrix=bt709:out_range=tv",
                                   "-colorspace", "bt709", "-color_range", "tv"]),
            ("sd-untagged", "640x360", ["-vf", "scale=out_color_matrix=bt601:out_range=tv"]),
            ("fullrange", "1280x720", ["-vf", "scale=out_color_matrix=bt709:out_range=pc",
                                       "-colorspace", "bt709", "-color_range", "pc"]),
        ]
        for tag, size, extra in cases:
            fx = os.path.join(tmp, tag + ".mkv")
            ff("-f", "lavfi", "-i", col.format(size), *extra, "-pix_fmt", "yuv420p",
               "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", fx)
            w, h = map(int, size.split("x"))
            img = snapshot(fx, tmp, tag)
            if not img:
                check(f"{tag}: screenshot written", False)
                continue
            got, ref = center(img), ref_pixel(fx, w, h)
            check(f"{tag}: matches ffmpeg's conversion", close(got, ref, 4), f"rtv={got} ffmpeg={ref}")
        # 4: HDR10 grey at the reference-white PQ code (0.5807 → 148).
        fx = os.path.join(tmp, "pq.mkv")
        ff("-f", "lavfi", "-i", "color=c=0x949494:size=1280x720:rate=10:duration=3",
           "-vf", "scale=out_color_matrix=bt2020:out_range=tv", "-pix_fmt", "yuv420p10le",
           "-color_trc", "smpte2084", "-color_primaries", "bt2020", "-colorspace", "bt2020nc",
           "-color_range", "tv", "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", fx)
        img = snapshot(fx, tmp, "pq")
        if img:
            got = center(img)
            check("HDR10: reference white tone-mapped (≈231, not raw ≈148)",
                  all(220 <= c <= 242 for c in got), f"rtv={got}")
        else:
            check("HDR10: screenshot written", False)
        # 5: interlaced (each field from a different moment → combing).
        fx = os.path.join(tmp, "ilace.mkv")
        ff("-f", "lavfi", "-i", "testsrc2=size=640x480:rate=50:duration=3",
           "-vf", "scroll=horizontal=0.03,tinterlace=mode=interleave_top,setfield=tff", "-flags", "+ildct+ilme",
           "-c:v", "libx264", "-preset", "ultrafast", "-x264-params", "interlaced=1:tff=1", fx)
        img = snapshot(fx, tmp, "ilace")
        if img:
            w, h, pix = img

            def comb(step):
                # Mean |p[y] - avg(p[y-step], p[y+step])|: with combing
                # the other field's lines (step 1) stick out far more
                # than the same field's (step 2).
                tot = n = 0
                for y in range(h // 4, 3 * h // 4):
                    a, b, c = (y - step) * w * 3, y * w * 3, (y + step) * w * 3
                    for x in range(0, w * 3, 7):
                        tot += abs(pix[b + x] - (pix[a + x] + pix[c + x]) / 2)
                        n += 1
                return tot / n

            c1, c2 = comb(1), comb(2)
            check("interlaced: no combing in the picture", c1 < 0.6 * c2 and c1 < 6,
                  f"step-1={c1:.1f} step-2={c2:.1f}")
        else:
            check("interlaced: screenshot written", False)
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)
    if FAILS:
        print(f"[color] {len(FAILS)} failures: {FAILS}")
        return 1
    print("[color] ALL OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
