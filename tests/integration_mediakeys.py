#!/usr/bin/env python3
"""Integration test: desktop media controls (MPRIS, Linux).

Runs under its own private session bus (dbus-run-session) so it never
touches the desktop's. With rtv playing in a pty:
  1. it registers org.mpris.MediaPlayer2.rtv.instance<pid>, reports
     PlaybackStatus=Playing and the file name as title;
  2. PlayPause → Paused (the video stops advancing), again → Playing;
  3. Seek(+5 s) → the video PTS jump ~5 s;
  4. Stop → rtv quits with exit 0.

Skips where there's no MPRIS support (not Linux, no dbus-run-session /
busctl).

Usage: python3 tests/integration_mediakeys.py [binary_path]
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

RTV = os.environ.get("RTV_BIN") or os.path.join(
    os.path.dirname(__file__), "..", "target", "release", "rtv"
)
if len(sys.argv) > 1:
    RTV = sys.argv[1]
FAILS = []
IFACE = "org.mpris.MediaPlayer2.Player"
OBJ = "/org/mpris/MediaPlayer2"


def check(name, ok, detail=""):
    print(f"[mediakeys] {'OK' if ok else 'FAIL'}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


def busctl(*args):
    return subprocess.run(["busctl", "--user", *args], capture_output=True, text=True, timeout=10).stdout


def inner():
    tmp = tempfile.mkdtemp(prefix="rtv-mk-")
    try:
        fx = os.path.join(tmp, "clip.mp4")
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "lavfi", "-i",
                        "testsrc2=size=320x180:rate=30:duration=30", "-c:v", "libx264",
                        "-preset", "ultrafast", "-g", "30", fx], check=True)
        log = os.path.join(tmp, "sync.log")
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        env = dict(os.environ, TERM="xterm-256color", RTV_SYNC_LOG=log, RTV_CONFIG="none")
        p = subprocess.Popen([RTV, fx, "--no-audio", "--backend", "ascii"], stdin=s, stdout=s,
                             stderr=subprocess.DEVNULL, env=env, close_fds=True)
        os.close(s)

        def drain(d):
            end = time.time() + d
            while time.time() < end and p.poll() is None:
                if select.select([m], [], [], 0.1)[0]:
                    try:
                        os.read(m, 65536)
                    except OSError:
                        pass

        def pts():
            last = None
            for line in open(log):
                f = line.split()
                if not line.startswith("#") and len(f) >= 3:
                    last = float(f[2])
            return last

        drain(2.5)
        name = f"org.mpris.MediaPlayer2.rtv.instance{p.pid}"
        check("registers its MPRIS name", name in busctl("list"), name)
        status = busctl("get-property", name, OBJ, IFACE, "PlaybackStatus")
        check("PlaybackStatus = Playing", "Playing" in status, status.strip())
        meta = busctl("get-property", name, OBJ, IFACE, "Metadata")
        check("title = file name", "clip.mp4" in meta, meta.strip()[:120])

        busctl("call", name, OBJ, IFACE, "PlayPause")
        drain(0.6)
        a = pts()
        drain(1.0)
        b = pts()
        st = busctl("get-property", name, OBJ, IFACE, "PlaybackStatus")
        check("PlayPause → paused, video stops", a == b and "Paused" in st, f"{a} → {b}, {st.strip()}")
        busctl("call", name, OBJ, IFACE, "PlayPause")
        drain(1.0)
        c = pts()
        check("PlayPause again → plays", c is not None and b is not None and c > b + 0.5, f"{b} → {c}")

        before = pts()
        busctl("call", name, OBJ, IFACE, "Seek", "x", "5000000")
        drain(1.2)
        after = pts()
        check("Seek(+5 s) jumps ahead", before is not None and after is not None and
              5.0 <= after - before <= 7.0, f"{before} → {after}")

        busctl("call", name, OBJ, IFACE, "Stop")
        try:
            p.wait(timeout=8)
        except subprocess.TimeoutExpired:
            os.write(m, b"q")
            p.wait(timeout=5)
        check("Stop → quits with exit 0", p.returncode == 0, f"exit={p.returncode}")
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)


def main():
    if os.environ.get("RTV_MK_INNER"):
        inner()
        return 1 if FAILS else 0
    if (not sys.platform.startswith("linux") or not shutil.which("dbus-run-session")
            or not shutil.which("busctl") or not shutil.which("ffmpeg") or not os.path.isfile(RTV)):
        print("[mediakeys] SKIP: needs Linux, dbus-run-session, busctl, ffmpeg and the binary")
        return 0
    env = dict(os.environ, RTV_MK_INNER="1")
    r = subprocess.run(["dbus-run-session", "--", sys.executable, os.path.abspath(__file__), RTV],
                       env=env)
    print("[mediakeys] ALL OK" if r.returncode == 0 else "[mediakeys] FAILED")
    return r.returncode


if __name__ == "__main__":
    sys.exit(main())
