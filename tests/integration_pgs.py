#!/usr/bin/env python3
"""Integration test: real PGS (Blu-ray) bitmap subtitles.

ffmpeg can't render text into bitmap subtitles, so this test writes a
genuine .sup stream by hand (PCS/WDS/PDS/ODS/END segments, RLE
objects, YCbCr palette) and muxes it into MKV with `-c:s copy`. Then,
on a black video with the ascii backend (black → ' ', white → '@'):

  1. with --sid 1 a white box appears in the lower half while the
     display set is active (0.5–4 s),
  2. it disappears after the clearing display set (4 s),
  3. the box sits where the composition puts it (horizontal centre,
     lower third),
  4. `j` cycles it off (Off is the next choice after the only track).

Usage: python3 tests/integration_pgs.py [binary_path]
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

import pyte

RTV = os.environ.get("RTV_BIN") or os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rtv"
)
if len(sys.argv) > 1:
    RTV = sys.argv[1]
COLS, ROWS = 100, 30
W, H = 640, 360
BOX = (220, 250, 200, 60)  # x, y, w, h
FAILS = []


def check(name, ok, detail=""):
    print(f"[pgs] {'OK' if ok else 'FAIL'}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


# ------------------------------------------------------------ .sup writer
def seg(kind, pts, body):
    t = int(pts * 90000)
    return b"PG" + struct.pack(">IIBH", t, t, kind, len(body)) + body


def rle_line(runs):
    out = bytearray()
    for color, n in runs:
        while n > 0:
            l = min(n, 16383)
            if color == 0:
                out += bytes([0, l]) if l < 64 else bytes([0, 0x40 | (l >> 8), l & 0xFF])
            elif l == 1:
                out.append(color)
            elif l < 64:
                out += bytes([0, 0x80 | l, color])
            else:
                out += bytes([0, 0xC0 | (l >> 8), l & 0xFF, color])
            n -= l
    return bytes(out) + b"\x00\x00"


def display_set(pts, comp_no, show):
    x, y, w, h = BOX
    if show:
        pcs = struct.pack(">HHBHBBBB", W, H, 0x10, comp_no, 0x80, 0, 0, 1)
        pcs += struct.pack(">HBBHH", 0, 0, 0, x, y)
    else:
        pcs = struct.pack(">HHBHBBBB", W, H, 0x10, comp_no, 0x00, 0, 0, 0)
    wds = struct.pack(">BBHHHH", 1, 0, x, y, w, h)
    out = seg(0x16, pts, pcs) + seg(0x17, pts, wds)
    if show:
        # Palette: 0 = transparent, 1 = opaque white (Y Cr Cb A).
        pds = struct.pack(">BB", 0, 0) + bytes([0, 16, 128, 128, 0, 1, 235, 128, 128, 255])
        # Object: white box with a 4 px transparent border.
        rows = [rle_line([(0, w)])] * 4
        rows += [rle_line([(0, 4), (1, w - 8), (0, 4)])] * (h - 8)
        rows += [rle_line([(0, w)])] * 4
        data = b"".join(rows)
        ods = struct.pack(">HBB", 0, 0, 0xC0) + (len(data) + 4).to_bytes(3, "big")
        ods += struct.pack(">HH", w, h) + data
        out += seg(0x14, pts, pds) + seg(0x15, pts, ods)
    return out + seg(0x80, pts, b"")


# ------------------------------------------------------------ test
def run(fx, args, script):
    """Plays `fx`; script = [(t, key or None)]; returns pyte snapshots."""
    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", RTV_CONFIG="none")
    p = subprocess.Popen([RTV, fx, "--no-audio", "--backend", "ascii", *args],
                         stdin=s, stdout=s, stderr=subprocess.DEVNULL, env=env, close_fds=True)
    os.close(s)
    screen = pyte.Screen(COLS, ROWS)
    stream = pyte.ByteStream(screen)
    t0 = time.time()
    shots = []
    for t, k in script:
        while time.time() - t0 < t:
            if select.select([m], [], [], 0.05)[0]:
                try:
                    stream.feed(os.read(m, 65536))
                except OSError:
                    break
        if k:
            os.write(m, k)
        else:
            shots.append(list(screen.display))
    os.write(m, b"q")
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()
    return shots, p.returncode


def box_cells(lines):
    cells = [(r, c) for r, line in enumerate(lines[:ROWS - 2]) for c, ch in enumerate(line) if ch in "@%#"]
    return cells


def main():
    if not shutil.which("ffmpeg") or not os.path.isfile(RTV):
        print("[pgs] SKIP: ffmpeg or binary missing")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-pgs-")
    try:
        sup = os.path.join(tmp, "s.sup")
        with open(sup, "wb") as f:
            f.write(display_set(0.5, 0, True) + display_set(4.0, 1, False))
        vid = os.path.join(tmp, "v.mp4")
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "lavfi", "-i",
                        f"color=c=black:size={W}x{H}:rate=25:duration=8",
                        "-c:v", "libx264", "-preset", "ultrafast", vid], check=True)
        fx = os.path.join(tmp, "pgs.mkv")
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", vid, "-i", sup, "-map", "0",
                        "-map", "1", "-c", "copy", fx], check=True)
        codec = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "s", "-show_entries",
                                "stream=codec_name", "-of", "csv=p=0", fx],
                               capture_output=True, text=True).stdout.strip()
        check("fixture: MKV carries a PGS stream", codec == "hdmv_pgs_subtitle", codec)

        shots, rc = run(fx, ["--sid", "1"], [(2.5, None), (6.0, None)])
        on, off = box_cells(shots[0]), box_cells(shots[1])
        check("--sid 1: box shown at 2.5 s", len(on) >= 20, f"{len(on)} cells")
        check("cleared after the 4 s display set", len(off) == 0, f"{len(off)} cells")
        if on:
            rows = [r for r, _ in on]
            cols = [c for _, c in on]
            # Video area = ROWS minus HUD/sub rows; the box spans
            # y 250..310 of 360 → lower third, centred horizontally.
            mid_c = (min(cols) + max(cols)) / 2
            check("box placed: lower third, centred",
                  min(rows) > (ROWS - 2) * 0.55 and abs(mid_c - COLS / 2) < COLS * 0.1,
                  f"rows {min(rows)}..{max(rows)} cols {min(cols)}..{max(cols)}")
        check("--sid 1: exit 0", rc == 0, f"exit={rc}")

        shots, rc = run(fx, ["--sid", "1"], [(1.5, b"j"), (3.0, None)])
        check("j: cycles the bitmap track off", len(box_cells(shots[0])) == 0,
              f"{len(box_cells(shots[0]))} cells")
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)
    if FAILS:
        print(f"[pgs] {len(FAILS)} failures: {FAILS}")
        return 1
    print("[pgs] ALL OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
