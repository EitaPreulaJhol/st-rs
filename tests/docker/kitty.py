#!/usr/bin/env python3
"""Kitty graphics protocol client for the end-to-end tests, run inside st.

Usage: kitty.py WORKDIR

Writes into WORKDIR:
  kitty_cell     "cw ch", from CSI 16 t
  kitty_replies  the terminal's replies, one per line (ESC shown as ^[)
  kitty_ready    once the first screen is drawn
then waits for kitty_go, deletes the red image and writes kitty_deleted.

Screen (40x10 cells):
  row 0-1, col 0-2   red RGBA image sent in chunks, exactly 3x2 cells
  row 3,   col 10-11 green PNG, 2x2 pixels scaled to c=2,r=1, z=-1
  row 5-6, col 0-1   blue image through Unicode placeholders (2x2)
  row 8,   col 0-1   yellow image below cell backgrounds; col 0 has a
                     blue background, col 1 the default one
"""

import base64
import os
import select
import struct
import sys
import time
import tty
import zlib

WORK = sys.argv[1]
FD = sys.stdin.fileno()
OUT = sys.stdout.buffer


def put(b):
    OUT.write(b)
    OUT.flush()


def read_reply(end, timeout=5.0):
    buf = b""
    deadline = time.time() + timeout
    while not buf.endswith(end) and time.time() < deadline:
        r, _, _ = select.select([FD], [], [], 0.1)
        if r:
            buf += os.read(FD, 4096)
    return buf


def apc(ctrl, payload=b""):
    data = b";" + base64.b64encode(payload) if payload else b""
    put(b"\x1b_G" + ctrl.encode() + data + b"\x1b\\")


def chunked(ctrl, payload):
    enc = base64.b64encode(payload)
    chunks = [enc[i:i + 4096] for i in range(0, len(enc), 4096)]
    for k, c in enumerate(chunks):
        more = 1 if k + 1 < len(chunks) else 0
        head = (ctrl + ",") if k == 0 else ""
        put(b"\x1b_G" + f"{head}m={more}".encode() + b";" + c + b"\x1b\\")


def png(w, h, rgb):
    raw = b"".join(b"\x00" + bytes(rgb) * w for _ in range(h))

    def chunk(kind, data):
        crc = zlib.crc32(kind + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw))
            + chunk(b"IEND", b""))


def main():
    tty.setraw(FD)
    replies = []

    put(b"\x1b[16t")
    cell = read_reply(b"t").decode()
    _, ch, cw = cell.lstrip("\x1b[").rstrip("t").split(";")
    cw, ch = int(cw), int(ch)
    with open(os.path.join(WORK, "kitty_cell"), "w") as f:
        f.write(f"{cw} {ch}\n")

    # Support detection: query, then DA1.
    apc("a=q,i=31,s=1,v=1,f=24,t=d", b"\0\0\0")
    put(b"\x1b[c")
    replies.append(read_reply(b"c"))

    put(b"\x1b[?25l\x1b[H\x1b[2J")

    # 1: red, 3x2 cells exactly, chunked.
    w, h = 3 * cw, 2 * ch
    chunked(f"a=T,f=32,s={w},v={h},i=1", bytes([255, 0, 0, 255]) * (w * h))
    replies.append(read_reply(b"\x1b\\"))

    # 2: green PNG under the text layer, scaled into 2x1 cells.
    put(b"\x1b[4;11H")
    apc("a=T,f=100,i=2,c=2,r=1,z=-1,q=1", png(2, 2, (0, 255, 0)))

    # 3: blue, through Unicode placeholders.  The image has the aspect
    # ratio of the 2x2 cell box so it fills it.
    apc(f"a=t,f=24,s={cw},v={ch},i=3,q=2", bytes([0, 0, 255]) * (cw * ch))
    apc("a=p,U=1,i=3,c=2,r=2,q=2")
    d = ["̅", "̍"]
    ph = "\U0010EEEE"
    put(f"\x1b[6;1H\x1b[38;5;3m{ph}{d[0]}{d[0]}{ph}{d[0]}{d[1]}".encode())
    put(f"\x1b[7;1H{ph}{d[1]}{ph}\x1b[39m".encode())

    # 4: yellow, below non-default cell backgrounds.
    put(b"\x1b[9;1H")
    apc("a=T,f=24,s=2,v=1,i=4,c=2,r=1,C=1,z=-2000000000,q=2",
        bytes([255, 255, 0]) * 2)
    put(b"\x1b[48;2;0;0;255m \x1b[0m")

    with open(os.path.join(WORK, "kitty_replies"), "w") as f:
        for r in replies:
            f.write(r.decode(errors="replace").replace("\x1b", "^[") + "\n")
    with open(os.path.join(WORK, "kitty_ready"), "w") as f:
        f.write("ready\n")

    go = os.path.join(WORK, "kitty_go")
    while not os.path.exists(go):
        time.sleep(0.05)
    apc("a=d,d=I,i=1")
    with open(os.path.join(WORK, "kitty_deleted"), "w") as f:
        f.write("deleted\n")
    time.sleep(30)


if __name__ == "__main__":
    main()
