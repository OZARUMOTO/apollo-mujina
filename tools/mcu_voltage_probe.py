#!/usr/bin/env python3
"""Ask each Compac A2 MCU what its core rail is doing, and whether the
voltage set point is actually being applied.

The open question it answers: when a stick reports ~180 mV instead of the
270 mV set point, is the MCU holding a stale/low set point (a command
problem, fixable in software) or is the regulator genuinely sagging under
load (a power path/cable problem)?

It reads telemetry, re-sends the 270 mV set point, then commands a *lower*
200 mV to see whether the reported rail follows. Everything ends back at
270 mV. Only lower-than-target values are exercised, so the ASIC is never
over-volted.

Run with the miner stopped: only one process may hold each tty.

Usage: mcu_voltage_probe.py [port ...]
"""

import glob
import os
import select
import sys
import termios
import time

BAUD = 115200
TARGET_BYTE = 270 // 5  # MCU takes the set point in 5 mV units: 54
TEST_BYTE = 200 // 5


def open_port(path: str, baud: int) -> int:
    fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    iflag, oflag, cflag, lflag, _ispeed, _ospeed, cc = termios.tcgetattr(fd)
    cflag = termios.CS8 | termios.CREAD | termios.CLOCAL
    cc[termios.VMIN] = 0
    cc[termios.VTIME] = 0
    speed = getattr(termios, f"B{baud}")
    termios.tcsetattr(fd, termios.TCSANOW, [0, 0, cflag, 0, speed, speed, cc])
    return fd


def read_exact(fd: int, count: int, timeout: float) -> bytes:
    out = bytearray()
    deadline = time.time() + timeout
    while len(out) < count and time.time() < deadline:
        ready, _, _ = select.select([fd], [], [], 0.05)
        if not ready:
            continue
        try:
            chunk = os.read(fd, count - len(out))
        except BlockingIOError:
            continue
        if not chunk:
            break
        out += chunk
    return bytes(out)


def flush_input(fd: int) -> None:
    while True:
        ready, _, _ = select.select([fd], [], [], 0.02)
        if not ready:
            return
        try:
            if not os.read(fd, 64):
                return
        except BlockingIOError:
            return


def command(fd: int, payload: bytes) -> bytes:
    flush_input(fd)
    os.write(fd, payload)
    time.sleep(0.1)  # the MCU needs a moment, as in cgminer's driver
    return read_exact(fd, 1, 0.4)


def telemetry(fd: int):
    flush_input(fd)
    os.write(fd, b"G.")
    reply = read_exact(fd, 7, 0.5)
    if len(reply) < 7:
        return None
    scale = lambda b: b / 255.0  # noqa: E731
    return {
        "vin_mv": int(scale(reply[0]) * 2.048 * 12 * 1000),
        "iin_ma": int(scale(reply[1]) * 2.048 * 3.125 * 1000),
        "vout_mv": int(scale(reply[2]) * 2.048 / 2 * 1000),
        "die_c": round(reply[4] * 175 / 255 - 50, 1),
    }


def probe(path: str) -> None:
    print(f"\n=== {path}")
    try:
        fd = open_port(path, BAUD)
    except Exception as exc:  # noqa: BLE001 - report and continue
        print(f"  open failed: {exc}")
        return

    try:
        before = telemetry(fd)
        if before is None:
            print("  no telemetry reply")
            return
        print(f"  as found        : {before}")

        command(fd, bytes([ord("V"), TARGET_BYTE]))
        command(fd, b"BO")
        time.sleep(0.4)
        after_target = telemetry(fd)
        print(f"  after V{BYTE_STR(TARGET_BYTE)}/BO : {after_target}")

        command(fd, bytes([ord("V"), TEST_BYTE]))
        time.sleep(0.4)
        after_test = telemetry(fd)
        print(f"  after V{BYTE_STR(TEST_BYTE)}    : {after_test}")

        command(fd, bytes([ord("V"), TARGET_BYTE]))
        time.sleep(0.4)
        restored = telemetry(fd)
        print(f"  restored 270 mV: {restored}")

        def rail(t):
            return t["vout_mv"] if t else None

        tracks = (
            rail(after_test) is not None
            and rail(after_target) is not None
            and abs(rail(after_test) - rail(after_target)) > 25
        )
        print(
            "  --> MCU TRACKS the set point"
            if tracks
            else "  --> rail does not follow commands (sag under load)"
        )
    finally:
        os.close(fd)


def BYTE_STR(byte: int) -> str:
    """The MCU takes the value as a raw byte, but the reply is friendlier
    when the number is shown as the millivolts a human asked for."""
    return f"{byte * 5}mV"


def main() -> None:
    paths = sys.argv[1:] or sorted(glob.glob("/dev/cu.usbserial-*1"))
    if not paths:
        raise SystemExit("no MCU ports found")
    for path in paths:
        probe(path)


if __name__ == "__main__":
    main()
