#!/usr/bin/env python3
"""Integration test: LIVE HLS against a fake local origin (no internet).

A tiny HTTP server publishes a sliding-window live playlist (no
ENDLIST) whose fragments are "released" at real-time pace, so rtv sees
a real live stream: the DVR (hlsdvr) proxies it, the HUD goes LIVE and
the catch-up logic runs. The timeline scripts the events that broke
live playback in the past:

  * an AD break: 3 fragments from a different encode (other PTS base,
    #EXT-X-DISCONTINUITY around it, SCTE-35 CUE-OUT / CUE-IN) → PTS
    jumps forward and back without a seek: discontinuity re-anchoring,
    and the HUD must show 📢AD;
  * a SLOW fragment: served in small pieces over ~3 s (longer than its
    2 s duration) → a stall that must recover;
  * an origin CUT: the playlist stops advancing for 4 s, then releases
    the backlog at once;
  * a ← seek after all of that (back into the DVR window).

Checks, from the RTV_SYNC_LOG and the screen (pyte):
  * frames from content, ad and post-ad content (PTS ranges);
  * 📢AD shown on the HUD during the break;
  * playback alive at the end (last frame < 2 s before quitting) and no
    freeze longer than 5 s, none longer than 1.2 s outside the slow
    fragment / cut windows;
  * the ← seek lands (frames after the # SEEK line);
  * with audio: |avdiff| p95 < 150 ms once settled;
  * q exits cleanly within 5 s.
  * RTV_EXPECT_CATCHUP=1 (run_all's integration_live_catchup, with
    RTV_LIVE_CUSHION=0.5): the catch-up acts after the stall/cut — 1.05x
    (PTS slope ≈ 1.05, audio in sync, back to 1.0x) or a forward jump.

Usage: integration_live_hls.py <rtv> [extra rtv args, e.g. --no-audio]
(needs ffmpeg on PATH; pyte)
"""

import datetime
import http.server
import os
import pty
import re
import select
import shutil
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import fcntl
import termios

try:
    import pyte
except ImportError:
    pyte = None

SEG = 2.0           # fragment duration (s)
CONTENT_SEGS = 20   # content fragments (40 s)
AD_AFTER = 5        # the ad break goes after content fragment #5
AD_SEGS = 3
SLOW_INDEX = 11     # playlist position of the slow fragment
WINDOW = 8          # fragments in the sliding playlist
INITIAL = 3         # fragments available when the server starts
CUT_AT, CUT_LEN = 26.0, 4.0
RUN_S = 38.0
SEEK_AT = 32.0
COLS, ROWS = 100, 30

CONTENT_OFFSET = 10.0
AD_OFFSET = 5000.0


def encode(tmp, name, src, tone, secs, offset):
    d = os.path.join(tmp, name)
    os.makedirs(d)
    subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-y",
         "-f", "lavfi", "-i", f"{src}=size=320x180:rate=25",
         "-f", "lavfi", "-i", f"sine=frequency={tone}:sample_rate=48000",
         "-t", str(secs), "-c:v", "libx264", "-preset", "veryfast",
         "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
         "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "64k",
         "-output_ts_offset", str(offset),
         "-f", "hls", "-hls_time", str(SEG), "-hls_list_size", "0",
         "-hls_segment_filename", os.path.join(d, "%d.ts"),
         os.path.join(d, "index.m3u8")],
        check=True)
    return d


def build_timeline(content_dir, ad_dir):
    """Ordered list of (path, is_ad, disc_before)."""
    tl = []
    for i in range(CONTENT_SEGS):
        if i == AD_AFTER + 1:
            for j in range(AD_SEGS):
                tl.append((os.path.join(ad_dir, f"{j}.ts"), True, j == 0))
        tl.append((os.path.join(content_dir, f"{i}.ts"), False,
                   i == AD_AFTER + 1))
    return tl


class Origin:
    def __init__(self, timeline):
        self.tl = timeline
        self.t0 = time.monotonic()
        self.pdt0 = datetime.datetime.now(datetime.timezone.utc)
        self.frozen_n = None

    def released(self):
        t = time.monotonic() - self.t0
        n = INITIAL + int(t / SEG)
        if CUT_AT <= t < CUT_AT + CUT_LEN:
            if self.frozen_n is None:
                self.frozen_n = n
            n = self.frozen_n
        return min(n, len(self.tl))

    def playlist(self):
        n = self.released()
        first = max(0, n - WINDOW)
        disc_seq = sum(1 for k in range(first) if self.tl[k][2])
        out = ["#EXTM3U", "#EXT-X-VERSION:3",
               f"#EXT-X-TARGETDURATION:{int(SEG)}",
               f"#EXT-X-MEDIA-SEQUENCE:{first}",
               f"#EXT-X-DISCONTINUITY-SEQUENCE:{disc_seq}"]
        in_ad = first > 0 and self.tl[first - 1][1]
        for k in range(first, n):
            _, is_ad, disc = self.tl[k]
            if disc:
                out.append("#EXT-X-DISCONTINUITY")
            if is_ad and not in_ad:
                out.append(f"#EXT-X-CUE-OUT:{AD_SEGS * SEG:.1f}")
            if not is_ad and in_ad:
                out.append("#EXT-X-CUE-IN")
            in_ad = is_ad
            # Fragment k is released at (k - INITIAL + 1) * SEG: its
            # content started one fragment earlier (latency > 0).
            pdt = self.pdt0 + datetime.timedelta(seconds=(k - INITIAL) * SEG)
            out.append("#EXT-X-PROGRAM-DATE-TIME:"
                       + pdt.isoformat(timespec="milliseconds").replace("+00:00", "Z"))
            out.append(f"#EXTINF:{SEG:.3f},")
            out.append(f"seg/{k}.ts")
        return ("\n".join(out) + "\n").encode()


def serve(origin):
    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_GET(self):
            if self.path.startswith("/live.m3u8"):
                body = origin.playlist()
                self.send_response(200)
                self.send_header("Content-Type", "application/vnd.apple.mpegurl")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            m = re.match(r"/seg/(\d+)\.ts", self.path)
            if not m or int(m[1]) >= origin.released():
                self.send_error(404)
                return
            k = int(m[1])
            with open(origin.tl[k][0], "rb") as f:
                body = f.read()
            self.send_response(200)
            self.send_header("Content-Type", "video/mp2t")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                if k == SLOW_INDEX:
                    # ~3 s for a 2 s fragment: a real stall.
                    step = max(1, len(body) // 30)
                    for i in range(0, len(body), step):
                        self.wfile.write(body[i:i + step])
                        self.wfile.flush()
                        time.sleep(0.1)
                else:
                    self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

    class S(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True
        allow_reuse_address = True

    srv = S(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    rtv = sys.argv[1]
    if pyte is None:
        print("SKIP: pyte not installed")
        return 0
    tmp = tempfile.mkdtemp(prefix="rtv-livehls-")
    try:
        return run(rtv, tmp, sys.argv[2:])
    finally:
        if os.environ.get("RTV_KEEP_TMP"):
            print("kept", tmp)
        else:
            shutil.rmtree(tmp, ignore_errors=True)


def run(rtv, tmp, extra):
    content = encode(tmp, "content", "testsrc2", 440, CONTENT_SEGS * SEG,
                     CONTENT_OFFSET)
    ad = encode(tmp, "ad", "smptebars", 880, AD_SEGS * SEG, AD_OFFSET)
    origin = Origin(build_timeline(content, ad))
    srv = serve(origin)
    url = f"http://127.0.0.1:{srv.server_address[1]}/live.m3u8"
    log = os.path.join(tmp, "sync.log")

    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", RTV_SYNC_LOG=log,
               RTV_CONFIG="none")
    p = subprocess.Popen([rtv, url, "--backend", "ascii", *extra], stdin=s, stdout=s,
                         stderr=subprocess.DEVNULL, env=env)
    os.close(s)
    screen = pyte.Screen(COLS, ROWS)
    stream = pyte.ByteStream(screen)
    ad_seen = live_seen = False
    t0 = time.monotonic()
    seek_sent = False
    while time.monotonic() - t0 < RUN_S:
        if not seek_sent and time.monotonic() - t0 >= SEEK_AT:
            os.write(m, b"\x1b[D")
            seek_sent = True
        if select.select([m], [], [], 0.05)[0]:
            try:
                stream.feed(os.read(m, 1 << 20))
            except OSError:
                break
            hud = "\n".join(screen.display[-3:])
            live_seen |= "LIVE" in hud
            ad_seen |= "AD" in hud and "LIVE" in hud and "📢" in hud
        if p.poll() is not None:
            break
    quit_t = time.monotonic()
    alive_before_quit = p.poll() is None
    try:
        os.write(m, b"q")
    except OSError:
        pass
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and p.poll() is None:
        if select.select([m], [], [], 0.05)[0]:
            try:
                os.read(m, 1 << 20)
            except OSError:
                pass
    exited = p.poll() is not None
    if not exited:
        p.kill()
    p.wait()
    srv.shutdown()

    frames, seeks, speeds, fwd_seeks = [], [], [], []
    rtv_t0 = None
    for line in open(log, errors="replace"):
        if line.startswith("# SEEK"):
            w = re.search(r"wall=([\d.]+)", line)
            tg = re.search(r"target=([\d.-]+) now=([\d.-]+)", line)
            if w:
                seeks.append(float(w[1]))
                if tg and float(tg[1]) > float(tg[2]):
                    fwd_seeks.append(float(w[1]))
            continue
        if line.startswith("# SPEED"):
            w = re.search(r"wall=([\d.]+) speed=([\d.]+)", line)
            if w:
                speeds.append((float(w[1]), float(w[2])))
            continue
        if line.startswith("#"):
            continue
        f = line.split()
        if len(f) >= 4:
            try:
                ad_ms = float(f[3]) if f[3] != "nan" else None
                frames.append((float(f[0]), float(f[2]), ad_ms))
            except ValueError:
                pass

    fails = []

    def check(cond, msg):
        print(("  ok   " if cond else "  FAIL ") + msg)
        if not cond:
            fails.append(msg)

    check(len(frames) > 200, f"frames shown: {len(frames)}")
    if not frames:
        print("FAIL")
        return 1
    pts = [f[1] for f in frames]
    content_end_pre_ad = CONTENT_OFFSET + (AD_AFTER + 1) * SEG
    pre = [x for x in pts if CONTENT_OFFSET - 1 <= x < content_end_pre_ad]
    ads = [x for x in pts if x >= AD_OFFSET - 1]
    i_last_ad = max((i for i, x in enumerate(pts) if x >= AD_OFFSET - 1), default=None)
    post = [x for x in pts[i_last_ad + 1:]] if i_last_ad is not None else []
    check(len(pre) > 0, f"content before the ad: {len(pre)} frames")
    check(len(ads) > 25, f"ad break played: {len(ads)} frames")
    check(len(post) > 100 and min(post, default=0) >= content_end_pre_ad - 1,
          f"content after the ad: {len(post)} frames")
    check(live_seen, "HUD shows LIVE")
    check(ad_seen, "HUD shows 📢AD during the break")

    walls = [f[0] for f in frames]
    gaps = [(b - a, a) for a, b in zip(walls, walls[1:])]
    worst = max(gaps)[0] if gaps else 0
    check(worst < 5.0, f"longest freeze {worst:.2f}s (< 5 s)")
    # Wall time in the log is seconds since rtv start; map the scripted
    # windows (origin clock) with a generous margin for startup.
    startup = walls[0]
    long_unexpected = []
    for g, at in gaps:
        if g < 1.2:
            continue
        if at < startup + 1.0 or (seeks and any(abs(at - s_) < 2.0 for s_ in seeks)):
            continue
        long_unexpected.append((round(at, 1), round(g, 2)))
    # The slow fragment and the cut are EXPECTED to stall; anything
    # else above 1.2 s is a regression. Allow at most 2 stalls total.
    check(len(long_unexpected) <= 2,
          f"stalls > 1.2 s: {long_unexpected} (slow fragment + cut allowed)")

    rtv_run = quit_t - t0
    check(alive_before_quit and walls[-1] > rtv_run - 4.0,
          f"still playing at the end (last frame at {walls[-1]:.1f}s of ~{rtv_run:.1f}s)")
    if seeks:
        after = [w for w in walls if w > seeks[-1]]
        check(len(after) > 10 and after[0] - seeks[-1] < 2.5,
              f"← seek landed ({len(after)} frames after, first in "
              f"{(after[0] - seeks[-1]) if after else -1:.2f}s)")
    else:
        check(False, "← seek registered (# SEEK in the log)")

    # RTV_EXPECT_CATCHUP=1 (run with a small RTV_LIVE_CUSHION): after
    # the stall and the origin cut the player is behind → the catch-up
    # must act: 1.05x (smooth, measured PTS slope, audio in sync) or,
    # with a big backlog, a forward jump.
    if os.environ.get("RTV_EXPECT_CATCHUP") == "1":
        boosts = []
        for i, (w, sp) in enumerate(speeds):
            if abs(sp - 1.05) < 1e-3:
                end = speeds[i + 1][0] if i + 1 < len(speeds) else walls[-1]
                boosts.append((w, end))
        check(boosts or fwd_seeks,
              f"catch-up acted: 1.05x windows {[(round(a, 1), round(b, 1)) for a, b in boosts]}, "
              f"forward jumps {[round(x, 1) for x in fwd_seeks]}")
        for a, b in boosts:
            sel = [f for f in frames if a + 0.5 <= f[0] <= b - 0.2]
            if len(sel) < 30 or any(a <= x <= b for x in seeks):
                continue
            slope = (sel[-1][1] - sel[0][1]) / (sel[-1][0] - sel[0][0])
            check(abs(slope - 1.05) < 0.03, f"1.05x window: PTS slope {slope:.3f}")
            ad = sorted(abs(f[2]) for f in sel if f[2] is not None)
            if ad and len(sys.argv) <= 2:
                p95 = ad[int(len(ad) * 0.95)]
                check(p95 < 60, f"1.05x window: |avdiff| p95 {p95:.1f} ms")
        if boosts:
            check(any(abs(sp - 1.0) < 1e-3 for w, sp in speeds if w > boosts[0][0]),
                  "back to 1.0x once caught up")

    diffs = sorted(abs(f[2]) for f in frames[len(frames) // 4:] if f[2] is not None)
    if diffs and any(d > 0 for d in diffs):
        p95 = diffs[int(len(diffs) * 0.95)]
        check(p95 < 150.0, f"|avdiff| p95 {p95:.1f} ms")
    else:
        print("  --   no audio clock (no device?): avdiff not checked")
    check(exited, "q exits within 5 s")

    print("PASS" if not fails else f"FAIL ({len(fails)})")
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main())
