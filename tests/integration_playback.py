#!/usr/bin/env python3
"""Integration test: playback controls (speed, frame step, A-B loop,
screenshot, playlist, --resume) in a real pty, measured through
RTV_SYNC_LOG (`wall master pts avdiff drops dec_w dec_h`).

  1. speed: `]` x3 → 1.5x — the video PTS advance 1.5 s per wall
     second WITH AUDIO (time-stretched audio stays the master clock,
     |avdiff| small); Backspace → back to 1.0x.
  2. frame step: `.` pauses and shows exactly the next frame (+1/30 s),
     `,` goes back one; space resumes in sync.
  3. A-B loop: `b` at A, `b` at B → playback wraps back to A.
  4. screenshot: `s` writes a native-size (320x180) PNG into
     $RTV_SCREENSHOT_DIR.
  5. playlist: two files, `n` → the second one plays (its square
     aspect shows in the log's decoder dims), q exits 0.
  6. --resume: quit at ~12 s, start again → first frame ≈ 12 s.

Usage: python3 tests/integration_playback.py [binary_path]
"""

import fcntl
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

RTV = os.environ.get("RTV_BIN") or os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rtv"
)
if len(sys.argv) > 1:
    RTV = sys.argv[1]

COLS, ROWS = 100, 30
FPS = 30
FAILS = []


def check(name, ok, detail=""):
    tag = "OK" if ok else "FAIL"
    print(f"[playback] {tag}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


def make_fixture(path, size, dur):
    subprocess.run(
        [
            "ffmpeg", "-y", "-v", "error",
            "-f", "lavfi", "-i", f"testsrc2=size={size}:rate={FPS}:duration={dur}",
            "-f", "lavfi", "-i", f"sine=frequency=440:sample_rate=48000:duration={dur}",
            "-c:v", "libx264", "-preset", "ultrafast", "-g", "30",
            "-c:a", "aac", "-shortest", path,
        ],
        check=True,
    )


class Rtv:
    def __init__(self, args, log, extra_env=None):
        self.log = log
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        env = dict(os.environ, TERM="xterm-256color", RTV_SYNC_LOG=log, RTV_CONFIG="none")
        env.update(extra_env or {})
        self.p = subprocess.Popen(
            [RTV, *args, "--backend", "ascii"],
            stdin=s, stdout=s, stderr=subprocess.DEVNULL, env=env, close_fds=True,
        )
        os.close(s)
        self.m = m
        # Log walls are seconds since rtv started (wall_now_f64).
        self.t0 = time.time()

    def now(self):
        return time.time() - self.t0

    def drain(self, dur):
        end = time.time() + dur
        while time.time() < end:
            r, _, _ = select.select([self.m], [], [], 0.1)
            if r:
                try:
                    os.read(self.m, 65536)
                except OSError:
                    time.sleep(0.05)
            if self.p.poll() is not None:
                return

    def key(self, k, wait=0.0):
        os.write(self.m, k)
        self.drain(wait)

    def quit(self):
        self.key(b"q", 0.3)
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.p.send_signal(signal.SIGTERM)
            time.sleep(1)
            self.p.poll()
        if self.p.poll() is None:
            self.p.kill()
        return self.p.returncode

    def frames(self):
        out = []
        with open(self.log) as f:
            for line in f:
                if line.startswith("#"):
                    continue
                p = line.split()
                if len(p) >= 7:
                    out.append((float(p[0]), float(p[1]), float(p[2]), float(p[3]),
                                int(p[5]), int(p[6])))
        return out


def slope(frames, t0, t1):
    """PTS advance per wall second over [t0, t1] (wall clock)."""
    sel = [f for f in frames if t0 <= f[0] <= t1]
    if len(sel) < 10:
        return None, sel
    return (sel[-1][2] - sel[0][2]) / (sel[-1][0] - sel[0][0]), sel


def test_speed(tmp, fx):
    log = os.path.join(tmp, "speed.log")
    r = Rtv([fx], log)
    r.drain(3)
    w_fast = r.now()
    r.key(b"]]]", 4.5)           # 1.0 → 1.1 → 1.25 → 1.5
    w_norm = r.now()
    r.key(b"\x7f", 3.5)          # Backspace → 1.0
    w_end = r.now()
    rc = r.quit()
    check("speed: exit 0", rc == 0, f"exit={rc}")
    fr = r.frames()
    s_fast, sel_f = slope(fr, w_fast + 1.5, w_norm)
    s_norm, sel_n = slope(fr, w_norm + 1.5, w_end)
    check("speed: 1.5x after `]` x3", s_fast is not None and abs(s_fast - 1.5) < 0.08,
          f"slope={s_fast}")
    check("speed: 1.0x after Backspace", s_norm is not None and abs(s_norm - 1.0) < 0.06,
          f"slope={s_norm}")
    if sel_f:
        worst = max(abs(f[3]) for f in sel_f)
        check("speed: audio stays in sync at 1.5x", worst < 80, f"max |avdiff|={worst:.1f} ms")


def test_step_ab_shot(tmp, fx):
    log = os.path.join(tmp, "step.log")
    shots = os.path.join(tmp, "shots")
    os.makedirs(shots)
    r = Rtv([fx], log, {"RTV_SCREENSHOT_DIR": shots})
    r.drain(3)
    n0 = len(r.frames())
    r.key(b".", 0.6)
    r.key(b".", 0.6)
    r.key(b".", 0.6)
    r.key(b",", 1.5)
    fr = r.frames()
    stepped = [f[2] for f in fr[n0:]]
    # The tail of the log: 3 forward steps then 1 back.
    tail = stepped[-4:]
    if len(tail) == 4:
        d = [round((b - a) * FPS) for a, b in zip(tail, tail[1:])]
        check("frame step: +1, +1 frame then -1", d == [1, 1, -1],
              f"pts={['%.3f' % t for t in tail]}")
    else:
        check("frame step: frames logged while paused", False, f"{len(stepped)} frames")
    # Screenshot while paused (native 320x180).
    r.key(b"s", 2.0)
    pngs = [f for f in os.listdir(shots) if f.endswith(".png")]
    ok = False
    if pngs:
        with open(os.path.join(shots, pngs[0]), "rb") as f:
            head = f.read(24)
        w, h = struct.unpack(">II", head[16:24])
        ok = head[:8] == b"\x89PNG\r\n\x1a\n" and (w, h) == (320, 180)
        check("screenshot: valid 320x180 PNG", ok, f"{pngs[0]} {w}x{h}")
    else:
        check("screenshot: PNG written", False, "no file")
    # Resume after stepping: in sync again.
    n1 = len(r.frames())
    r.key(b" ", 3)
    after = r.frames()[n1:]
    late = [f for f in after[15:]]
    if late:
        worst = max(abs(f[3]) for f in late)
        check("resume after step: in sync", worst < 80, f"max |avdiff|={worst:.1f} ms")
    # A-B loop: A now, B 2 s later → playback wraps back near A.
    a_pts = r.frames()[-1][2]
    r.key(b"b", 2.0)
    r.key(b"b", 5.0)
    fr = r.frames()
    seq = [f[2] for f in fr if f[0] > r.now() - 4.5]
    wraps = sum(1 for x, y in zip(seq, seq[1:]) if y < x - 1.0)
    check("A-B loop: wraps back to A", wraps >= 1, f"A≈{a_pts:.2f} wraps={wraps}")
    if wraps:
        lo = min(seq)
        check("A-B loop: lands near A (keyframe <= A)", a_pts - 1.2 <= lo <= a_pts + 0.3,
              f"lowest pts={lo:.2f} A≈{a_pts:.2f}")
    rc = r.quit()
    check("step/ab/shot: exit 0", rc == 0, f"exit={rc}")


def test_playlist(tmp, fx, fx2):
    log = os.path.join(tmp, "pl.log")
    r = Rtv([fx, fx2], log)
    r.drain(3)
    r.key(b"n", 3)
    rc = r.quit()
    fr = r.frames()
    # Decoder dims are fitted to the terminal: tell the entries apart
    # by aspect ratio (16:9 vs 1:1).
    dims = {(f[4], f[5]) for f in fr}
    square = any(abs(w / h - 1.0) < 0.15 for w, h in dims if h)
    check("playlist: second entry plays after n", square, f"dims={sorted(dims)}")
    check("playlist: q exits 0", rc == 0, f"exit={rc}")


def test_resume(tmp, fx):
    state = os.path.join(tmp, "state")
    env = {"RTV_STATE_DIR": state}
    log = os.path.join(tmp, "res1.log")
    r = Rtv([fx, "--resume"], log, env)
    r.drain(2.5)
    r.key(b"\x1b[C", 1.0)        # → +5 s
    r.key(b"\x1b[C", 4.0)        # → +5 s
    last = r.frames()[-1][2]
    rc = r.quit()
    check("resume: first run exits 0", rc == 0, f"exit={rc}")
    log2 = os.path.join(tmp, "res2.log")
    r2 = Rtv([fx, "--resume"], log2, env)
    r2.drain(3)
    r2.quit()
    fr = r2.frames()
    first = fr[0][2] if fr else None
    check("resume: second run starts where the first left",
          first is not None and last - 1.5 <= first <= last + 0.5,
          f"left at {last:.2f}, restarted at {first}")


def main():
    if not shutil.which("ffmpeg"):
        print("[playback] SKIP: ffmpeg not available")
        return 0
    if not os.path.isfile(RTV):
        print(f"[playback] SKIP: binary not found: {RTV}")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-playback-")
    fx = os.path.join(tmp, "a.mp4")
    fx2 = os.path.join(tmp, "b.mp4")
    make_fixture(fx, "320x180", 40)
    make_fixture(fx2, "192x192", 10)
    try:
        test_speed(tmp, fx)
        test_step_ab_shot(tmp, fx)
        test_playlist(tmp, fx, fx2)
        test_resume(tmp, fx)
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print(f"[playback] kept {tmp}")
    if FAILS:
        print(f"[playback] {len(FAILS)} failures: {FAILS}")
        return 1
    print("[playback] ALL OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
