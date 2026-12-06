#!/usr/bin/env python3
"""CI test (Termux): plays a video WITH AUDIO through the pulse backend
and checks that the audio clock anchors and advances.

Usage: termux_audio_check.py <path-to-rtv> <video-with-audio> [extra-rtv-args...]

How it checks REAL audio (not just "doesn't crash"):
  * RTV_AUDIO_DEBUG=/tmp/rtv_audio_dbg.log — written by SinkFeeder.fill()
    (the heart shared by the backends), ONE line per callback/write with
    the effective PTS being heard. If the pulse backend didn't connect,
    the writer didn't start, or the ring doesn't flow, the file stays
    empty or frozen.
  * Required: >= 20 writes, max PTS >= 1.0 s and reasonable monotonicity
    (>= 95 % non-negative deltas: the rate limiter may clamp, never go
    backwards).
  * Also required: exit 0 and the process finishing on its own (end of
    the video).
"""
import collections
import fcntl
import os
import pty
import signal
import struct
import sys
import termios
import threading
import time

TIMEOUT_SECS = 90
ROWS, COLS = 40, 120
# Termux has no /tmp: use $TMPDIR (its own prefix) when set.
DBG = os.path.join(os.environ.get("TMPDIR") or "/tmp", "rtv_audio_dbg.log")


def main() -> int:
    rtv, video = sys.argv[1], sys.argv[2]
    if os.path.exists(DBG):
        os.unlink(DBG)

    pid, fd = pty.fork()
    if pid == 0:  # child
        os.environ.setdefault("TERM", "xterm-256color")
        os.environ["RTV_AUDIO_DEBUG"] = DBG
        # NO --no-audio: the point is the whole audio pipeline.
        extra = sys.argv[3:]
        os.execvp(rtv, [rtv, "--verbose", "--backend", "ascii", *extra, video])

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    os.kill(pid, signal.SIGWINCH)

    tail: collections.deque = collections.deque(maxlen=200)

    def drain() -> None:
        try:
            while True:
                d = os.read(fd, 65536)
                if not d:
                    return
                tail.append(d)
        except OSError:
            pass

    threading.Thread(target=drain, daemon=True).start()

    deadline = time.time() + TIMEOUT_SECS
    status = None
    while time.time() < deadline:
        done, st = os.waitpid(pid, os.WNOHANG)
        if done == pid:
            status = st
            break
        time.sleep(0.25)
    else:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        sys.stderr.write("FAIL: timeout — rtv didn't finish on its own\n")
        _dump(tail)
        return 1

    code = os.waitstatus_to_exitcode(status)
    if code != 0:
        sys.stderr.write(f"FAIL: exit code {code}\n")
        _dump(tail)
        return 1

    # ---- Feeder log analysis ----
    if not os.path.exists(DBG):
        sys.stderr.write("FAIL: RTV_AUDIO_DEBUG wasn't created — the audio sink didn't start\n")
        _dump(tail)
        return 1
    pts = []
    with open(DBG) as f:
        for line in f:
            # "12.3456 cb#7 buf=1920 pts_first=0.1234 rep_delay=0.0500 set=0.0734"
            for tok in line.split():
                if tok.startswith("set="):
                    try:
                        pts.append(float(tok[4:]))
                    except ValueError:
                        pass
    n = len(pts)
    if n < 20:
        sys.stderr.write(f"FAIL: only {n} audio callbacks (>=20 required)\n")
        _dump(tail)
        return 1
    peak = max(pts)
    if peak < 1.0:
        sys.stderr.write(f"FAIL: the audio clock only reached {peak:.3f}s (>=1.0 required)\n")
        return 1
    nonneg = sum(1 for a, b in zip(pts, pts[1:]) if b >= a - 1e-9)
    ratio = nonneg / max(1, n - 1)
    if ratio < 0.95:
        sys.stderr.write(f"FAIL: clock monotonicity {ratio:.2%} (>=95% required)\n")
        return 1

    print(f"OK: {n} callbacks, max PTS {peak:.3f}s, monotonicity {ratio:.2%}")
    return 0


def _dump(tail: collections.deque) -> None:
    data = b"".join(tail)[-6000:]
    sys.stderr.write("--- tail of rtv output ---\n")
    sys.stderr.flush()
    sys.stderr.buffer.write(data + b"\n")
    sys.stderr.flush()


if __name__ == "__main__":
    sys.exit(main())
