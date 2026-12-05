#!/bin/bash
# Restart com.ozaru.mujina reliably (optionally at a new frequency).
#
# launchd returns "Bootstrap failed: 5: Input/output error" if the old
# instance still holds the CP2105 ttys, so this waits for the job and the
# serial ports to be released before bootstrapping, and retries.
#
# usage: mujina-restart.sh [freq_mhz]

set -u

PLIST="$HOME/Library/LaunchAgents/com.ozaru.mujina.plist"
TARGET="gui/$(id -u)/com.ozaru.mujina"
freq="${1:-}"

if [ -n "$freq" ]; then
  /usr/bin/python3 - "$freq" "$PLIST" <<'PY'
import plistlib, sys
freq, path = sys.argv[1], sys.argv[2]
with open(path, "rb") as fh:
    d = plistlib.load(fh)
d.setdefault("EnvironmentVariables", {})["MUJINA_GEKKO_FREQ_MHZ"] = freq
with open(path, "wb") as fh:
    plistlib.dump(d, fh)
print(f"freq -> {freq} MHz")
PY
fi

pkill -f mujina-minerd 2>/dev/null
launchctl bootout "$TARGET" 2>/dev/null

for _ in $(seq 1 20); do
  if ! launchctl print "$TARGET" >/dev/null 2>&1 \
     && ! pgrep -f mujina-minerd >/dev/null \
     && ! lsof /dev/cu.usbserial-* >/dev/null 2>&1; then
    break
  fi
  sleep 1
done

for attempt in $(seq 1 6); do
  if launchctl bootstrap "gui/$(id -u)" "$PLIST" 2>/dev/null; then
    echo "bootstrapped (attempt $attempt)"
    exit 0
  fi
  sleep 3
done

echo "failed to bootstrap com.ozaru.mujina" >&2
exit 1
