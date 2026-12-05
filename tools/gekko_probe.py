#!/usr/bin/env python3
"""Probe GekkoScience Compac A2 sticks for the ASIC serial channel.

Each stick is a CP2105 dual-UART presenting two ttys. One carries the
BM1370 ASIC in standard BM13xx framing (0x55 0xAA + CRC5), the other
carries the board's telemetry MCU. This script listens passively on
every port, then sends a broadcast ChipId read and reports what came
back, so we know which port to drive and whether the framing matches
mujina's expectations.

Usage: gekko_probe.py [port ...]
"""

import glob
import os
import select
import sys
import termios
import time


def crc5(data: bytes) -> int:
    crc = 0x1F
    for byte in data:
        for i in range(7, -1, -1):
            bit = (byte >> i) & 1
            top = (crc >> 4) & 1
            crc = ((crc << 1) & 0x1F) ^ (0x05 if top ^ bit else 0)
    return crc


def frame(payload: bytes) -> bytes:
    return b"\x55\xaa" + payload + bytes([crc5(payload)])


# Broadcast read of chip register 0x00 (ChipId), matching the reference
# vector 55 aa 52 05 00 00 0a used by esp-miner and mujina.
READ_CHIP_ID = frame(bytes([0x52, 0x05, 0x00, 0x00]))


def open_port(path: str, baud: int) -> int:
    fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    attrs = termios.tcgetattr(fd)
    iflag, oflag, cflag, lflag, ispeed, ospeed, cc = attrs
    iflag = 0
    oflag = 0
    lflag = 0
    cflag = termios.CS8 | termios.CREAD | termios.CLOCAL
    cc[termios.VMIN] = 0
    cc[termios.VTIME] = 0
    speed = getattr(termios, f"B{baud}", None)
    if speed is None:
        raise SystemExit(f"unsupported baud {baud}")
    termios.tcsetattr(
        fd, termios.TCSANOW, [iflag, oflag, cflag, lflag, speed, speed, cc]
    )
    return fd


def drain(fd: int, seconds: float) -> bytes:
    out = bytearray()
    deadline = time.time() + seconds
    while time.time() < deadline:
        ready, _, _ = select.select([fd], [], [], 0.1)
        if not ready:
            continue
        try:
            chunk = os.read(fd, 4096)
        except BlockingIOError:
            continue
        if chunk:
            out += chunk
    return bytes(out)


def looks_like_bm13xx(data: bytes) -> bool:
    """True if any 11-byte window is a valid AA 55 response frame."""
    for i in range(len(data) - 10):
        if data[i] == 0xAA and data[i + 1] == 0x55:
            if crc5(data[i + 2 : i + 11]) == 0:
                return True
    return False


def probe(path: str) -> None:
    print(f"\n=== {path}")
    try:
        fd = open_port(path, 115200)
    except Exception as exc:  # noqa: BLE001 - report and continue
        print(f"  open failed: {exc}")
        return

    try:
        passive = drain(fd, 1.0)
        print(f"  passive 1s: {len(passive)} bytes")
        if passive:
            print(f"    {passive[:64].hex(' ')}")

        for attempt in range(1, 4):
            os.write(fd, READ_CHIP_ID)
            resp = drain(fd, 0.4)
            print(f"  chipid read #{attempt}: {len(resp)} bytes {resp[:32].hex(' ')}")
            if looks_like_bm13xx(resp):
                print("  --> VALID BM13xx response frames: this is the ASIC port")
                break
            time.sleep(0.1)
    finally:
        os.close(fd)


def main() -> None:
    ports = sys.argv[1:] or sorted(glob.glob("/dev/cu.usbserial-GS_*"))
    if not ports:
        raise SystemExit("no /dev/cu.usbserial-GS_* ports found")
    print(f"probing {len(ports)} ports")
    for port in ports:
        probe(port)


if __name__ == "__main__":
    main()
