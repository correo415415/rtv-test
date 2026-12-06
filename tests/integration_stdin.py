#!/usr/bin/env python3
"""Integration test: `rtv -` (media piped into stdin) in a real pty.

The pty is the terminal (keys and output), the media comes through a
pipe on stdin:
  1. mkv / mpegts / mp4 piped at once: plays to the end (pts ≈ 6 s
     reached), audio in sync, exit 0 on EOF;
  2. a SLOW pipe (the file trickles in over ~4 s): playback starts
     before the data is complete and still reaches the end;
  3. keys still work: ← after 3 s seeks back (served from the spool);
  4. `rtv -` with a terminal on stdin fails with exit 2 and a hint.

Usage: python3 tests/integration_stdin.py [binary_path]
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
import threading
import time

RTV = os.environ.get("RTV_BIN") or os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rtv"
)
if len(sys.argv) > 1:
    RTV = sys.argv[1]
FAILS = []
DUR = 7


def check(name, ok, detail=""):
    print(f"[stdin] {'OK' if ok else 'FAIL'}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


def play(path, log, slow=False, keys=(), timeout=25):
    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", RTV_SYNC_LOG=log, RTV_CONFIG="none")
    p = subprocess.Popen([RTV, "-", "--backend", "ascii"], stdin=subprocess.PIPE, stdout=s,
                         stderr=subprocess.DEVNULL, env=env, close_fds=True,
                         preexec_fn=lambda: (os.setsid(), fcntl.ioctl(s, termios.TIOCSCTTY, 0)))
    os.close(s)
    data = open(path, "rb").read()

    def feed():
        try:
            if slow:
                step = len(data) // 40
                for i in range(0, len(data), step):
                    p.stdin.write(data[i:i + step])
                    p.stdin.flush()
                    time.sleep(0.1)
            else:
                p.stdin.write(data)
            p.stdin.close()
        except BrokenPipeError:
            pass

    threading.Thread(target=feed, daemon=True).start()
    t0 = time.time()
    pending = list(keys)
    while p.poll() is None and time.time() - t0 < timeout:
        if pending and time.time() - t0 >= pending[0][0]:
            os.write(m, pending.pop(0)[1])
        if select.select([m], [], [], 0.1)[0]:
            try:
                os.read(m, 65536)
            except OSError:
                pass
    if p.poll() is None:
        os.write(m, b"q")
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
    frames = []
    if os.path.exists(log):
        for line in open(log):
            f = line.split()
            if not line.startswith("#") and len(f) >= 4:
                frames.append((float(f[0]), float(f[2]), float(f[3])))
    return p.returncode, frames


def main():
    if not shutil.which("ffmpeg") or not os.path.isfile(RTV):
        print("[stdin] SKIP: ffmpeg or binary missing")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-stdin-")
    try:
        mkv = os.path.join(tmp, "a.mkv")
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "lavfi", "-i",
                        f"testsrc2=size=320x180:rate=30:duration={DUR}", "-f", "lavfi", "-i",
                        f"sine=frequency=440:duration={DUR}", "-c:v", "libx264", "-preset",
                        "ultrafast", "-g", "30", "-c:a", "aac", mkv], check=True)
        for ext, fmt in (("ts", "mpegts"), ("mp4", "mp4")):
            subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", mkv, "-c", "copy", "-f", fmt,
                            os.path.join(tmp, "a." + ext)], check=True)
        for ext in ("mkv", "ts", "mp4"):
            rc, fr = play(os.path.join(tmp, "a." + ext), os.path.join(tmp, ext + ".log"))
            last = max((f[1] for f in fr), default=0)
            check(f"{ext}: plays to the end and exits 0", rc == 0 and last > DUR - 1.5,
                  f"exit={rc} last pts={last:.2f} frames={len(fr)}")
            late = [abs(f[2]) for f in fr[30:]]
            if late:
                check(f"{ext}: audio in sync", max(late) < 80, f"max |avdiff|={max(late):.1f} ms")
        rc, fr = play(mkv, os.path.join(tmp, "slow.log"), slow=True)
        first = fr[0][0] if fr else None
        last = max((f[1] for f in fr), default=0)
        check("slow pipe: starts before the input is complete", first is not None and first < 3.5,
              f"first frame at {first}")
        check("slow pipe: reaches the end, exit 0", rc == 0 and last > DUR - 1.5,
              f"exit={rc} last pts={last:.2f}")
        rc, fr = play(mkv, os.path.join(tmp, "seek.log"), keys=[(3.5, b"\x1b[D")])
        back = any(b[1] < a[1] - 1.0 for a, b in zip(fr, fr[1:]))
        check("keys from the terminal: ← seeks back", back, f"frames={len(fr)}")
        check("seek: exit 0", rc == 0, f"exit={rc}")
        # stdin is a terminal → refused.
        m, s = pty.openpty()
        p = subprocess.run([RTV, "-"], stdin=s, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                           env=dict(os.environ, RTV_CONFIG="none"), timeout=10)
        os.close(s)
        os.close(m)
        check("terminal on stdin: exit 2 with a hint",
              p.returncode == 2 and b"stdin is a terminal" in p.stderr, f"exit={p.returncode}")
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)
    if FAILS:
        print(f"[stdin] {len(FAILS)} failures: {FAILS}")
        return 1
    print("[stdin] ALL OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
