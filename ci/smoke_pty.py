#!/usr/bin/env python3
"""CI smoke test: plays a WHOLE video in a real pty and requires exit 0.

Usage: smoke_pty.py <path-to-rtv> <path-to-video> [extra-rtv-args...]

Extra args are passed through as-is (e.g. --audio-backend none).

Replaces `script -qec` (util-linux 2.37's `script` on ubuntu-22.04
mishandles the runners' non-TTY stdin and the child died with SIGABRT).
Here the pty is born with a defined winsize (120x40), the output is
drained continuously (a pty with a full buffer blocks the child — lesson
learned in tests/integration_resize.py) and, if the process doesn't exit
cleanly, the tail of its output is dumped so the failure can be
diagnosed from the Actions log.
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

TIMEOUT_SECS = 60
ROWS, COLS = 40, 120


def dump_tail(tail: collections.deque) -> None:
    data = b"".join(tail)[-8000:]
    sys.stderr.write("--- tail of rtv output (diagnostics) ---\n")
    sys.stderr.flush()
    sys.stderr.buffer.write(data + b"\n")
    sys.stderr.flush()


def main() -> int:
    rtv, video = sys.argv[1], sys.argv[2]
    pid, fd = pty.fork()
    if pid == 0:  # child
        os.environ.setdefault("TERM", "xterm-256color")
        # --verbose: do NOT silence stderr -> a Rust panic ends up in the log.
        extra = sys.argv[3:]
        os.execvp(rtv, [rtv, "--verbose", "--no-audio", "--backend", "ascii", *extra, video])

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
        wpid, st = os.waitpid(pid, os.WNOHANG)
        if wpid:
            status = st
            break
        time.sleep(0.2)
    if status is None:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        print(f"FAIL: rtv didn't finish within {TIMEOUT_SECS}s", file=sys.stderr)
        dump_tail(tail)
        return 1

    code = os.waitstatus_to_exitcode(status)  # negative = signal
    if code != 0:
        print(f"FAIL: rtv exited with {code} (negative = signal)", file=sys.stderr)
        dump_tail(tail)
        return 1
    print("smoke OK: played through to EOF, exit 0")
    return 0


if __name__ == "__main__":
    sys.exit(main())
