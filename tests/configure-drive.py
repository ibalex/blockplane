#!/usr/bin/env python3
"""Drive `bp configure` in a pseudo-terminal and check what it shows (tests/lifecycle.sh).

    configure-drive.py BP POOL SYSTEMD(0|1)

Exit 0 when every check holds; prints each check like the shell tests.
"""
import os, pty, select, struct, sys, time, fcntl, termios
import pyte

bp, pool, systemd = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
COLS, ROWS = 140, 40
pid, fd = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm-256color"
    os.execv(bp, [bp, "configure"])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
screen = pyte.Screen(COLS, ROWS)
stream = pyte.ByteStream(screen)
failed = False


def pump(t):
    end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                stream.feed(os.read(fd, 65536))
            except OSError:
                return


def text():
    return "\n".join(screen.display)


def wait_for(what, t=15):
    end = time.time() + t
    while time.time() < end:
        pump(0.3)
        if what in text():
            return True
    return False


def check(desc, what, t=15):
    global failed
    if wait_for(what, t):
        print(f"  ok    {desc}")
    else:
        failed = True
        print(f"  FAIL  {desc}   (no {what!r} on the screen)")
        print("\n".join("        " + l.rstrip() for l in screen.display if l.strip()))


KEYS = {"enter": "\r", "esc": "\x1b", "ctrl-r": "\x12", "down": "\x1b[B"}


def press(*keys, wait=0.6):
    for k in keys:
        os.write(fd, KEYS.get(k, k).encode())
        pump(wait)


check("main screen: the table", "JOBS", 20)
check(f"main screen: the pool {pool}", pool)
press("j")
check("j opens the jobs window", "new job")
if systemd:
    check("the check job is listed", "bptest-chk")
    press("enter")
    check("Enter: Job Options", "Job Options")
    check("with Show Output", "Show Output")
    press("esc")
    press("ctrl-r")
    check("Ctrl+R asks first", "Confirm [yes|NO]")
    press("y", "e", "s", "enter", wait=0.2)
    check("it ran and the bottom line says so", "Run job bptest-chk now", 40)
    check("its LAST is fresh", "just now")
    check("still the jobs list", "new job")
press("esc")
check("Esc: back to the main table", "Ctrl+N new")
press("q", wait=1.5)
try:
    os.waitpid(pid, 0)
except ChildProcessError:
    pass
sys.exit(1 if failed else 0)
