#!/usr/bin/env python3
"""Live status page for the OZARU SV2 pool and the Compac A2 sticks.

Serves one page plus a JSON endpoint that aggregates:

  * pool metrics   http://127.0.0.1:9090/metrics  (Prometheus text)
  * miner boards   http://127.0.0.1:7785/api/v0/boards
  * node tip       http://127.0.0.1:3000/blocks/tip/height (esplora)

Usage: dashboard.py [port]   (default 8099, listens on all interfaces)

Every upstream is optional: if one is down the page shows what it can
and marks the rest unavailable, so the page stays useful during a
restart of any single component.
"""

import json
import os
import re
import subprocess
import sys
import urllib.request
from typing import Optional
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

POOL_METRICS = "http://127.0.0.1:9090/metrics"
MINER_BOARDS = "http://127.0.0.1:7785/api/v0/boards"
MINER_STATUS = "http://127.0.0.1:7785/api/v0/miner"
NODE_TIP = "http://127.0.0.1:3000/blocks/tip/height"

# Our own worker identity, so the page knows which pool client is us.
# The pool's per-channel hashrate is a short moving average: for minutes
# after a reconnect it reports a fraction of the real rate. For our own
# channel the miner's exact count is used instead.
POOL_USER = os.environ.get("MUJINA_POOL_USER") or None

TIMEOUT = 2.0

# Tracks the pool's block counter between polls so a new block can be
# announced once, on the page and as a macOS notification.
_blocks_state = {"value": None, "at": None}


def fetch(url: str) -> Optional[str]:
    """Fetch a URL, returning None instead of raising on failure."""
    try:
        with urllib.request.urlopen(url, timeout=TIMEOUT) as response:
            return response.read().decode("utf-8", "replace")
    except Exception:
        return None


def fetch_json(url: str):
    body = fetch(url)
    if body is None:
        return None
    try:
        return json.loads(body)
    except json.JSONDecodeError:
        return None


# Strips the label set from a Prometheus sample, keeping name and value.
SAMPLE = re.compile(r"^(?P<name>[a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{(?P<labels>.*)\})?\s+(?P<value>\S+)$")
LABEL = re.compile(r'(\w+)="([^"]*)"')


def parse_metrics(text: str) -> dict:
    """Turns the pool's Prometheus exposition into a summary."""
    hashrate_total = 0.0
    blocks = 0
    clients: dict[str, dict] = {}
    rejected: dict[str, dict[str, float]] = {}

    for line in text.splitlines():
        if line.startswith("#") or not line.strip():
            continue
        match = SAMPLE.match(line)
        if not match:
            continue
        name = match.group("name")
        labels = dict(LABEL.findall(match.group("labels") or ""))
        try:
            value = float(match.group("value"))
        except ValueError:
            continue

        identity = labels.get("user_identity")
        if identity is None:
            if name == "sv2_client_hashrate_total":
                hashrate_total = value
            elif name == "sv2_client_blocks_found_total":
                blocks = int(value)
            continue

        entry = clients.setdefault(
            identity, {"identity": identity, "hashrate": 0.0, "shares": 0.0, "rejected": 0.0}
        )
        if name == "sv2_client_channel_hashrate":
            entry["hashrate"] += value
        elif name == "sv2_client_shares_accepted_total":
            entry["shares"] = max(entry["shares"], value)
        elif name == "sv2_client_shares_rejected_total":
            rejected.setdefault(identity, {})
            rejected[identity][labels.get("error_code", "other")] = value

    for identity, reasons in rejected.items():
        clients[identity]["rejected"] = sum(reasons.values())

    return {
        "hashrate_total": hashrate_total,
        "blocks": blocks,
        "clients": sorted(clients.values(), key=lambda c: -c["hashrate"]),
    }


def parse_boards(boards) -> list[dict]:
    """Flattens the miner's board telemetry into one row per stick."""
    if not isinstance(boards, list):
        return []

    rows = []
    for board in boards:
        def first(name, key):
            for item in board.get(name) or []:
                if item.get(key) is not None:
                    return item[key]
            return None

        # One ASIC thread per stick, so the first thread's counters are the
        # stick's own hashrate and best share.
        threads = board.get("threads") or []
        thread = threads[0] if threads else {}

        powers = board.get("powers") or []
        input_power = next((p for p in powers if p.get("name") == "input"), None) or {}
        core_power = next((p for p in powers if p.get("name") == "core"), None) or {}

        rows.append(
            {
                "name": board.get("name"),
                "serial": board.get("serial"),
                "temp_c": first("temperatures", "temperature_c"),
                "fan_rpm": first("fans", "rpm"),
                "hashrate": thread.get("hashrate"),
                "best_share": thread.get("best_share"),
                "power_w": input_power.get("power_w"),
                "current_a": input_power.get("current_a"),
                "voltage_v": input_power.get("voltage_v"),
                # Target is ~0.270 V; much below that the ASIC is starved.
                "core_mv": None if core_power.get("voltage_v") is None
                else round(core_power["voltage_v"] * 1000),
            }
        )
    return rows


def announce_block(after: int, before: Optional[int]) -> None:
    """Raises a desktop notification for a newly found block."""
    found = after - (before or 0)
    message = f"{found} new block(s) found by the pool"
    try:
        subprocess.run(
            [
                "osascript",
                "-e",
                f'display notification "{message}" with title "OZARU: BLOCK FOUND" sound name "Glass"',
            ],
            timeout=5,
            check=False,
        )
    except Exception:
        # A headless session may not allow notifications; the page
        # banner is still raised.
        pass


def check_block_alert(pool: Optional[dict]) -> Optional[dict]:
    """Detects a block-count increase and records when it happened."""
    if not pool:
        return None

    current = pool["blocks"]
    previous = _blocks_state["value"]
    if previous is not None and current > previous:
        _blocks_state["at"] = datetime.now(timezone.utc).isoformat(timespec="seconds")
        announce_block(current, previous)
    _blocks_state["value"] = current

    if _blocks_state["at"] is None:
        return None
    return {"count": current, "at": _blocks_state["at"]}


def stats() -> dict:
    metrics_text = fetch(POOL_METRICS)
    pool = parse_metrics(metrics_text) if metrics_text else None
    block_alert = check_block_alert(pool)

    miner_status = fetch_json(MINER_STATUS)
    miner = None
    if isinstance(miner_status, dict):
        miner = {
            "hashrate": miner_status.get("hashrate"),
            "shares_submitted": miner_status.get("shares_submitted"),
            "best_share": miner_status.get("best_share"),
            "uptime_secs": miner_status.get("uptime_secs"),
        }

    tip = fetch(NODE_TIP)
    boards = parse_boards(fetch_json(MINER_BOARDS))

    own_estimate = None
    pool_total_exact = None
    if pool is not None:
        pool_total_exact = pool["hashrate_total"]
        if POOL_USER:
            own = next((c for c in pool["clients"] if c["identity"] == POOL_USER), None)
            if own is not None:
                own_estimate = own["hashrate"]
                if miner and miner.get("hashrate") is not None:
                    pool_total_exact = pool_total_exact - own["hashrate"] + miner["hashrate"]

    return {
        "updated": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "pool": pool,
        "pool_user": POOL_USER,
        "pool_total_exact": pool_total_exact,
        "own_pool_estimate": own_estimate,
        "block_alert": block_alert,
        "miner": miner,
        "node": {"tip": int(tip.strip()) if tip and tip.strip().isdigit() else None},
        "boards": boards,
        "sources": {
            "pool": metrics_text is not None,
            "miner": miner is not None,
            "node": tip is not None,
        },
    }


PAGE = """<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OZARU mining</title>
<style>
  :root { --bg:#0d1117; --card:#161b22; --line:#30363d; --text:#e6edf3;
          --dim:#8b949e; --good:#3fb950; --warn:#d29922; --bad:#f85149; }
  * { box-sizing:border-box; }
  body { margin:0; padding:24px; background:var(--bg); color:var(--text);
         font:14px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace; }
  h1 { font-size:18px; margin:0 0 4px; letter-spacing:.08em; }
  .sub { color:var(--dim); font-size:12px; margin-bottom:20px; }
  .grid { display:grid; gap:14px; grid-template-columns:repeat(auto-fit,minmax(210px,1fr)); }
  .card { background:var(--card); border:1px solid var(--line); border-radius:10px; padding:14px 16px; }
  .label { color:var(--dim); font-size:11px; text-transform:uppercase; letter-spacing:.1em; }
  .value { font-size:26px; font-weight:600; margin-top:6px; }
  .value small { font-size:13px; color:var(--dim); font-weight:400; }
  table { width:100%; border-collapse:collapse; margin-top:22px; }
  th, td { text-align:left; padding:9px 10px; border-bottom:1px solid var(--line); font-size:13px; }
  th { color:var(--dim); font-weight:500; text-transform:uppercase; font-size:11px; letter-spacing:.08em; }
  td.num, th.num { text-align:right; }
  .tag { font-size:11px; padding:1px 7px; border-radius:99px; border:1px solid var(--line); color:var(--dim); }
  .ok { color:var(--good); } .hot { color:var(--warn); } .bad { color:var(--bad); }
  .foot { color:var(--dim); font-size:11px; margin-top:18px; }
  .note { color:var(--dim); font-size:11px; margin-top:6px; }
  svg { display:block; width:100%; height:56px; margin-top:10px; }
</style>
</head>
<body>
<div id="banner" style="display:none; margin-bottom:18px; padding:16px 18px;
     border:1px solid #3fb950; border-radius:10px; background:#0f2d18; color:#3fb950;
     font-size:16px; font-weight:600; letter-spacing:.06em;">
  BLOCK FOUND — <span id="banner-time"></span>
</div>
<h1>OZARU MINING</h1>
<div class="sub" id="sub">connecting…</div>

<div class="grid">
  <div class="card"><div class="label">Stick hashrate (mujina)</div>
    <div class="value" id="miner-hr">–</div>
    <div class="note" id="miner-note"></div>
    <svg id="spark" viewBox="0 0 100 30" preserveAspectRatio="none">
      <polyline id="spark-line" fill="none" stroke="#3fb950" stroke-width="1.2"
                points="" vector-effect="non-scaling-stroke"/>
    </svg>
  </div>
  <div class="card"><div class="label">Pool total (ours exact)</div>
    <div class="value" id="pool-hr">–</div>
    <div class="note" id="pool-note"></div></div>
  <div class="card"><div class="label">Shares accepted</div>
    <div class="value" id="shares">–</div></div>
  <div class="card"><div class="label">Best share (sticks)</div>
    <div class="value" id="best">–</div></div>
  <div class="card"><div class="label">Blocks found</div>
    <div class="value" id="blocks">–</div></div>
  <div class="card"><div class="label">Node tip</div>
    <div class="value" id="tip">–</div></div>
</div>

<table>
  <thead><tr><th>Client</th><th class="num">Hashrate</th><th class="num">Accepted</th><th class="num">Rejected</th></tr></thead>
  <tbody id="clients"><tr><td colspan="4" class="tag">loading…</td></tr></tbody>
</table>

<table>
  <thead><tr><th>Stick</th><th class="num">Hashrate</th><th class="num">Best</th>
             <th class="num">Die °C</th><th class="num">Fan rpm</th>
             <th class="num">Input W</th><th class="num">Amps</th><th class="num">Volts</th>
             <th class="num">Core mV</th><th class="num">Status</th></tr></thead>
  <tbody id="boards"><tr><td colspan="10" class="tag">loading…</td></tr></tbody>
</table>
<div class="foot" id="stick-totals"></div>

<div class="foot" id="foot"></div>

<script>
const history = [];

function fmtHash(h) {
  if (h == null) return "–";
  const u = ["H/s","kH/s","MH/s","GH/s","TH/s","PH/s"];
  let i = 0, v = h;
  while (v >= 1000 && i < u.length - 1) { v /= 1000; i++; }
  return v.toFixed(v < 10 ? 2 : 1) + " " + u[i];
}
function fmt(n, digits = 0) {
  if (n == null) return "–";
  return Number(n).toLocaleString(undefined, {maximumFractionDigits: digits});
}
function fmtDiff(d) {
  if (d == null) return "–";
  // Difficulty is a plain ratio: whole numbers once it is large.
  return d >= 10 ? Math.round(d).toLocaleString() : d.toFixed(2);
}
function tempClass(c) { return c == null ? "" : c >= 65 ? "bad" : c >= 55 ? "hot" : "ok"; }
function coreClass(mv) { return mv == null ? "" : mv >= 260 ? "ok" : mv >= 230 ? "hot" : "bad"; }
function stickStatus(b) {
  if (b.core_mv == null) return ["no telemetry", ""];
  if (b.core_mv < 250) return ["rail low", "bad"];
  if (b.temp_c != null && b.temp_c >= 60) return ["hot", "bad"];
  if (b.core_mv < 265) return ["rail soft", "hot"];
  if (b.temp_c != null && b.temp_c >= 50) return ["warm", "hot"];
  return ["ok", "ok"];
}

function drawSpark() {
  if (history.length < 2) return;
  const max = Math.max(...history), min = Math.min(...history);
  const span = max - min || 1;
  const points = history.map((v, i) => {
    const x = (i / (history.length - 1)) * 100;
    const y = 30 - ((v - min) / span) * 28;
    return x.toFixed(2) + "," + y.toFixed(2);
  }).join(" ");
  document.getElementById("spark-line").setAttribute("points", points);
}

async function refresh() {
  try {
    const r = await fetch("/api/stats");
    const d = await r.json();
    const pool = d.pool;

    if (d.miner && d.miner.hashrate != null) {
      document.getElementById("miner-hr").textContent = fmtHash(d.miner.hashrate);
      document.getElementById("miner-note").textContent = d.miner.uptime_secs == null ? ""
        : `${fmt(d.miner.shares_submitted)} shares submitted · up ${Math.floor(d.miner.uptime_secs / 60)}m`;
      document.getElementById("best").textContent = fmtDiff(d.miner.best_share);
      history.push(d.miner.hashrate);
      if (history.length > 60) history.shift();
      drawSpark();
    } else {
      document.getElementById("miner-hr").textContent = "miner down";
    }

    if (pool) {
      /* The pool's per-channel hashrate is a short moving average: for
         minutes after a reconnect it reports a fraction of the real rate.
         Our own worker's count comes from the miner instead, so the total
         does not sag every time the miner restarts. */
      const total = d.pool_total_exact != null ? d.pool_total_exact : pool.hashrate_total;
      document.getElementById("pool-hr").textContent = fmtHash(total);
      const note = document.getElementById("pool-note");
      if (d.own_pool_estimate != null && d.miner && d.miner.hashrate) {
        const lagging = d.own_pool_estimate < d.miner.hashrate * 0.95;
        note.textContent = `pool sees ${fmtHash(d.own_pool_estimate)} of ours`
          + (lagging ? " (window still filling)" : "");
      } else {
        note.textContent = "sum of pool estimates";
      }
      const accepted = pool.clients.reduce((a, c) => a + c.shares, 0);
      document.getElementById("shares").textContent = fmt(accepted);
      document.getElementById("blocks").textContent = fmt(pool.blocks);
      document.getElementById("clients").innerHTML = pool.clients.map(c => {
        const own = d.pool_user && c.identity === d.pool_user;
        const hr = own && d.miner && d.miner.hashrate != null ? d.miner.hashrate : c.hashrate;
        return `
        <tr><td>${c.identity}${own ? ' <span class="tag ok">sticks</span>' : ''}</td>
        <td class="num">${fmtHash(hr)}</td>
        <td class="num ok">${fmt(c.shares)}</td>
        <td class="num ${c.rejected ? "bad" : ""}">${fmt(c.rejected)}</td></tr>`;
      }).join("") || '<tr><td colspan="4" class="tag">no clients connected</td></tr>';
    } else {
      document.getElementById("pool-hr").textContent = "pool down";
    }

    document.getElementById("tip").textContent = fmt(d.node.tip);

    document.getElementById("boards").innerHTML = d.boards.map(b => {
      const [label, cls] = stickStatus(b);
      return `
      <tr><td>${b.serial || b.name}</td>
      <td class="num">${b.hashrate ? fmtHash(b.hashrate) : "–"}</td>
      <td class="num">${fmtDiff(b.best_share)}</td>
      <td class="num ${tempClass(b.temp_c)}">${b.temp_c == null ? "–" : b.temp_c.toFixed(1)}</td>
      <td class="num">${fmt(b.fan_rpm)}</td>
      <td class="num">${b.power_w == null ? "–" : b.power_w.toFixed(1)}</td>
      <td class="num">${b.current_a == null ? "–" : b.current_a.toFixed(2)}</td>
      <td class="num">${b.voltage_v == null ? "–" : b.voltage_v.toFixed(2)}</td>
      <td class="num ${coreClass(b.core_mv)}">${b.core_mv == null ? "–" : b.core_mv}</td>
      <td class="num ${cls}">${label}</td></tr>`;
    }).join("") || '<tr><td colspan="10" class="tag">miner API unavailable</td></tr>';

    const watts = d.boards.reduce((a, b) => a + (b.power_w || 0), 0);
    const amps = d.boards.reduce((a, b) => a + (b.current_a || 0), 0);
    const rails = d.boards.map(b => b.core_mv).filter(v => v != null);
    const lowest = rails.length ? Math.min(...rails) : null;
    document.getElementById("stick-totals").textContent = d.boards.length
      ? `${d.boards.length} sticks · ${watts.toFixed(1)} W total · ${amps.toFixed(2)} A total`
        + (lowest == null ? "" : ` · lowest rail ${lowest} mV`)
      : "";

    const up = Object.entries(d.sources)
      .map(([k, v]) => `${k}:${v ? "up" : "down"}`).join("  ");
    document.getElementById("sub").textContent =
      `updated ${new Date(d.updated).toLocaleTimeString()}   ${up}`;
    if (d.block_alert && d.block_alert.at) {
      const when = new Date(d.block_alert.at);
      const fresh = (Date.now() - when.getTime()) < 30 * 60 * 1000;
      if (fresh) {
        document.getElementById("banner").style.display = "block";
        document.getElementById("banner-time").textContent = when.toLocaleString();
        document.title = "BLOCK FOUND — OZARU";
      }
    }

    document.getElementById("foot").textContent =
      "Refresh 5s · pool http://127.0.0.1:9090 · miner http://127.0.0.1:7785 · node esplora";
  } catch (e) {
    document.getElementById("sub").textContent = "dashboard API unreachable";
  }
}

refresh();
setInterval(refresh, 5000);
</script>
</body>
</html>
"""


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802 - http.server API
        if self.path in ("/", "/index.html"):
            body = PAGE.encode()
            content_type = "text/html; charset=utf-8"
        elif self.path.startswith("/api/stats"):
            body = json.dumps(stats()).encode()
            content_type = "application/json"
        else:
            self.send_error(404)
            return

        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):  # keep the console quiet
        pass


def main() -> None:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8099
    server = ThreadingHTTPServer(("0.0.0.0", port), Handler)
    print(f"dashboard on http://0.0.0.0:{port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
