#!/usr/bin/env python3
"""Integration test: chapters, remembered settings, playlist loop and
page, in a real pty (RTV_SYNC_LOG: `wall master pts avdiff drops dec_w dec_h`).

  1. chapters (0/10/20 s): PgUp → lands on 10 s, PgUp → 20 s, PgDn
     twice quickly → 10 s then 0 s; the HUD shows "§n/3" (current chapter).
  2. remembered volume/speed: `]` + ↓↓ then quit → the settings file
     says volume=90 speed=1.10 and the next run plays at 1.1x;
     --no-remember neither reads nor writes it; an explicit --speed
     wins over it.
  3. --loop-playlist: two 2 s files play 1,2,1,2… (the aspect ratio in
     the log alternates); `Tab` shows the playlist page.

Usage: python3 tests/integration_features.py [binary_path]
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
FAILS = []


def check(name, ok, detail=""):
    print(f"[features] {'OK' if ok else 'FAIL'}: {name}" + (f" — {detail}" if detail else ""))
    if not ok:
        FAILS.append(name)


def ff(*args):
    subprocess.run(["ffmpeg", "-y", "-v", "error", *args], check=True)


class Rtv:
    def __init__(self, args, log, env=None):
        self.log = log
        m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        e = dict(os.environ, TERM="xterm-256color", RTV_SYNC_LOG=log, RTV_CONFIG="none")
        e.update(env or {})
        self.p = subprocess.Popen([RTV, *args, "--backend", "ascii"], stdin=s, stdout=s,
                                  stderr=subprocess.DEVNULL, env=e, close_fds=True)
        os.close(s)
        self.m = m
        self.t0 = time.time()
        self.screen = b""

    def now(self):
        return time.time() - self.t0

    def drain(self, d):
        end = time.time() + d
        while time.time() < end:
            if select.select([self.m], [], [], 0.1)[0]:
                try:
                    self.screen = (self.screen + os.read(self.m, 65536))[-400000:]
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
        if self.p.poll() is None:
            self.p.kill()
        return self.p.returncode

    def frames(self):
        out = []
        for line in open(self.log):
            p = line.split()
            if not line.startswith("#") and len(p) >= 7:
                out.append((float(p[0]), float(p[2]), int(p[5]), int(p[6])))
        return out


def pts_after(r, wall):
    fr = [f for f in r.frames() if f[0] >= wall]
    return fr[0][1] if fr else None


def test_chapters(tmp, fx):
    r = Rtv([fx, "--no-audio"], os.path.join(tmp, "ch.log"))
    r.drain(2)
    got = []
    for k, wait in ((b"\x1b[5~", 1.5), (b"\x1b[5~", 1.5), (b"\x1b[6~", 0.7), (b"\x1b[6~", 1.5)):
        w = r.now()
        r.key(k, wait)
        got.append(pts_after(r, w + 0.25))
    r.screen = b""
    r.drain(3.0)                 # the chapter OSD covers the HUD 2.5 s
    hud = b"\xc2\xa71/3" in r.screen
    rc = r.quit()
    exp = [10, 20, 10, 0]
    ok = all(g is not None and e - 0.3 <= g <= e + 1.0 for g, e in zip(got, exp))
    check("chapters: PgUp/PgDn land on 10, 20, 10, 0 s", ok, f"pts={got}")
    check("chapters: HUD shows §1/3", hud)
    check("chapters: exit 0", rc == 0, f"exit={rc}")


def slope(fr, t0, t1):
    sel = [f for f in fr if t0 <= f[0] <= t1]
    return (sel[-1][1] - sel[0][1]) / (sel[-1][0] - sel[0][0]) if len(sel) > 10 else None


def test_settings(tmp, fx):
    state = os.path.join(tmp, "state")
    env = {"RTV_STATE_DIR": state}
    sfile = os.path.join(state, "settings")
    r = Rtv([fx], os.path.join(tmp, "s1.log"), env)
    r.drain(2)
    r.key(b"]", 0.3)
    r.key(b"\x1b[B\x1b[B", 0.5)
    r.quit()
    text = open(sfile).read() if os.path.exists(sfile) else ""
    check("settings: saved on quit", "volume=90" in text and "speed=1.10" in text, repr(text))
    # Measured once playback has settled: on CI (PulseAudio null sink)
    # the audio clock can take ~1 s to anchor, which skewed an early
    # window (slopes ×0.77 on both runners).
    r = Rtv([fx], os.path.join(tmp, "s2.log"), env)
    r.drain(5.5)
    r.quit()
    s = slope(r.frames(), 3.0, 5.5)
    check("settings: next run plays at the saved 1.1x", s is not None and abs(s - 1.1) < 0.06,
          f"slope={s}")
    r = Rtv([fx, "--speed", "1.5"], os.path.join(tmp, "s3.log"), env)
    r.drain(5.5)
    r.quit()
    s = slope(r.frames(), 3.0, 5.5)
    check("settings: explicit --speed wins", s is not None and abs(s - 1.5) < 0.08, f"slope={s}")
    os.remove(sfile)
    r = Rtv([fx, "--no-remember"], os.path.join(tmp, "s4.log"), env)
    r.drain(2)
    r.key(b"]", 0.5)
    r.quit()
    check("settings: --no-remember writes nothing", not os.path.exists(sfile))


def test_loop_playlist(tmp, a, b):
    r = Rtv([a, b, "--no-audio", "--loop-playlist"], os.path.join(tmp, "lp.log"))
    r.drain(9)
    alive = r.p.poll() is None
    rc = r.quit()
    seq = []
    for f in r.frames():
        kind = "sq" if f[3] and abs(f[2] / f[3] - 1) < 0.15 else "wide"
        if not seq or seq[-1] != kind:
            seq.append(kind)
    check("loop-playlist: still playing after the last entry", alive)
    check("loop-playlist: entries alternate 1,2,1,2", len(seq) >= 4, f"seq={seq}")
    check("loop-playlist: q exits 0", rc == 0, f"exit={rc}")


def test_playlist_page(tmp, fx):
    r = Rtv([fx, fx, "--no-audio"], os.path.join(tmp, "pp.log"))
    r.drain(2)
    r.screen = b""
    r.key(b"\t", 1.0)
    page = b"playlist (1/2)" in r.screen
    r.key(b"\t", 0.5)
    rc = r.quit()
    check("playlist page: Tab shows it", page)
    check("playlist page: exit 0", rc == 0, f"exit={rc}")


def main():
    if not shutil.which("ffmpeg") or not os.path.isfile(RTV):
        print("[features] SKIP: ffmpeg or binary missing")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-features-")
    try:
        meta = os.path.join(tmp, "ch.txt")
        with open(meta, "w") as f:
            f.write(";FFMETADATA1\n")
            for i, t in enumerate((0, 10, 20)):
                f.write(f"[CHAPTER]\nTIMEBASE=1/1000\nSTART={t * 1000}\nEND={(t + 10) * 1000}\n"
                        f"title=Part {i + 1}\n")
        ch = os.path.join(tmp, "ch.mkv")
        ff("-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=30", "-i", meta,
           "-map_metadata", "1", "-map_chapters", "1", "-c:v", "libx264", "-preset", "ultrafast",
           "-g", "15", ch)
        av = os.path.join(tmp, "av.mp4")
        ff("-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=20",
           "-f", "lavfi", "-i", "sine=frequency=440:duration=20",
           "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest", av)
        a = os.path.join(tmp, "a.mp4")
        b = os.path.join(tmp, "b.mp4")
        ff("-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2", "-c:v", "libx264",
           "-preset", "ultrafast", a)
        ff("-f", "lavfi", "-i", "testsrc2=size=192x192:rate=30:duration=2", "-c:v", "libx264",
           "-preset", "ultrafast", b)
        test_chapters(tmp, ch)
        test_settings(tmp, av)
        test_loop_playlist(tmp, a, b)
        test_playlist_page(tmp, ch)
    finally:
        if not os.environ.get("RTV_KEEP_TMP"):
            shutil.rmtree(tmp, ignore_errors=True)
    if FAILS:
        print(f"[features] {len(FAILS)} failures: {FAILS}")
        return 1
    print("[features] ALL OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
